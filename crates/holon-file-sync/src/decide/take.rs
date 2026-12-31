//! A text of a page or of a slot goes into the store.

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::BlockWriteField;

use super::Act;
use super::ActEnd;
use super::After;
use super::Asked;
use super::Facts;
use super::Job;
use super::Marks;
use super::Plan;
use super::StorePage;
use super::TookOff;
use super::absent_page;
use super::as_shipped;
use super::base_now;
use super::file_of_page;
use super::holds_base_lines;
use super::ids_now;
use super::moved;
use super::name::PathTitles;
use super::name::copy_has_no_title;
use super::name::outside_name_gives_way;
use super::name::refused_name;
use super::name::set_title;
use super::newer_file_has;
use super::nothing;
use super::old_blocks;
use super::page_for;
use super::page_hash;
use super::page_is_deleted;
use super::parse_page;
use super::parse_shown;
use super::refused_page;
use super::render;
use super::saved_after_the_record;
use super::shown;
use super::shown_page;
use super::shows_old_record;
use super::store_page;
use super::write::WriteCase;
use super::write::ended;
use super::write::new_record;
use super::write::page_gone;
use super::write::shows_base;
use super::write::with_follows;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::file_port::KeptCopy;
use crate::file_port::SlotName;
use crate::file_port::WhyKept;
use crate::format::Format;
use crate::format::Merge;
use crate::format::MergeEnd;
use crate::format::Parsed;
use crate::job::TailBefore;
use crate::lines;
use crate::moves;
use crate::notice::Answer;
use crate::notice::Choice;
use crate::notice::Versions;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Holds;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NoFile;
use crate::record::OpenWrite;
use crate::record::Overruled;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::Row;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::store_port::Applied;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;
use crate::store_port::LineNow;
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
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;
use crate::types::WallTime;

/// The answer was given on the texts that are there now.
pub(super) fn answer_case(answer: &Answer, facts: &Facts<'_>) -> Option<()> {
    let record = facts.record?;
    let now = Versions {
        file: shown(facts.disk).map(|s| TextHash::of(&s.text)),
        page: page_hash(facts, &record.file),
    };
    planted_faults::fault!(
        "holon-file-sync::f2-an-answer-does-not-compare-the-versions-that-the-user-saw",
        answer.saw == now,
        true
    )
    .then_some(())
}

pub(super) enum TakeCase<'a> {
    /// Nothing to decide now; the record stays as it is.
    Wait,
    /// The file has the title of its page only. The named one still shows the
    /// page as a line with its lines.
    WaitBeside(Option<FileKey>),
    /// Nothing to decide, and the refusal of the record has no reason any more.
    Unrefused,
    /// The page and its file are both gone.
    Ended,
    /// See [`WriteCase::OweRemoval`].
    OweRemoval,
    Refuse(Cause),
    /// The text of a slot is decided without a take-in: it is no page, it is
    /// cut in a letter, or its page is not in the store.
    /// A slot text that names another page: the user replaced the file of the
    /// page of the slot.
    OtherPageInSlot {
        shown: &'a Shown,
    },
    SlotAside {
        shown: &'a Shown,
        copy: bool,
    },
    /// See [`half_written`]. `copy`: the whole text of the write, when an older
    /// store lacks it.
    HalfWritten {
        shown: &'a Shown,
        copy: Option<Arc<str>>,
    },
    /// Ends an open write.
    Take {
        file: FileKey,
        shown: &'a Shown,
        base: Option<Arc<str>>,
        /// The text before an open write: its values are no edit of the user
        /// either.
        old: Option<Arc<str>>,
        /// `Yes`: an old value in the page is a new one.
        took_off: TookOff,
        /// The text of the last sync, or the one of the open write, when an
        /// older store lacks it: it tells only which lines the user deleted in
        /// the file.
        lost_sync: Option<Arc<str>>,
        rules_deletes: bool,
        keep_replaced: bool,
        /// A text that goes to a kept copy: the one of an open write or a slot
        /// that an older store lacks.
        open_text: Option<Arc<str>>,
    },
}

fn take_case<'a>(job: &Job, facts: &Facts<'a>) -> TakeCase<'a> {
    if matches!(store_page(facts.view), StorePage::NotNow)
        || super::moved::a_page_cannot_be_read(facts.view)
    {
        return TakeCase::Wait;
    }
    match absent_page(facts) {
        // Elsewhere: nobody can read the page of the line, see `line_as_page`.
        Some(LineNow::NotLoaded | LineNow::NotReachable(_) | LineNow::Elsewhere { .. }) => {
            return TakeCase::Wait;
        }
        Some(LineNow::Deleted | LineNow::NotHeld) | None => {}
        Some(LineNow::Here(_)) => unreachable!("absent_page refuses it"),
    }
    if let Job::TakeSlot(_) = job {
        let slot = facts.slot.expect("a slot job has its slot");
        let shown = match facts.disk {
            DiskSeen::Text(shown) => shown,
            DiskSeen::CutInLetter(shown) => return TakeCase::SlotAside { shown, copy: true },
            _ => return TakeCase::Wait,
        };
        if planted_faults::fault!(
            "holon-file-sync::a-blank-text-in-a-slot-is-taken-in",
            is_blank(&shown.text),
            false
        ) {
            return TakeCase::SlotAside { shown, copy: false };
        }
        let deleted = planted_faults::fault!(
            "holon-file-sync::a-late-save-makes-a-deleted-page-again",
            page_is_deleted(facts),
            false
        );
        if deleted
            || facts.record.is_none()
                && planted_faults::fault!(
                    "holon-file-sync::an-edit-in-a-removed-file-makes-the-deleted-page-again",
                    matches!(store_page(facts.view), StorePage::Absent),
                    false
                )
        {
            let news = slot_has_news(slot, &shown.text, facts) && !is_unwanted(shown, facts);
            let copy = planted_faults::fault!(
                "holon-file-sync::an-edit-in-a-removed-file-is-lost-without-a-copy",
                news,
                false
            ) || planted_faults::fault!(
                "holon-file-sync::the-old-text-of-a-removed-file-gets-a-kept-copy",
                false,
                true
            );
            return TakeCase::SlotAside { shown, copy };
        }
        let Ok(parsed) = parse_page(&slot.file, &shown.text, facts) else {
            return TakeCase::SlotAside { shown, copy: true };
        };
        if planted_faults::fault!(
            "holon-file-sync::a-slot-text-that-names-another-page-goes-into-the-page-of-the-slot",
            parsed
                .page
                .as_ref()
                .is_some_and(|named| *named != slot.page),
            false
        ) {
            return TakeCase::OtherPageInSlot { shown };
        }
        // Another file has the page: the text is of a new file at the path.
        if planted_faults::fault!(
            "holon-file-sync::a-slot-text-of-a-new-file-goes-into-the-page-of-the-renamed-one",
            !facts.alone && slot_lost_id(slot, &shown.text, facts.format),
            false
        ) {
            return TakeCase::SlotAside { shown, copy: true };
        }
        // The store went back over a take-in of this slot. No text says which
        // of its lines the user edited, so the store stays.
        let went_back = planted_faults::fault!(
            "holon-file-sync::a-slot-that-an-older-store-lost-counts-as-taken-in",
            went_back(slot, facts),
            false
        );
        return TakeCase::Take {
            file: slot.file.clone(),
            shown,
            base: known_text(planted_faults::fault!(
                "holon-file-sync::f71-the-text-of-an-older-slot-is-compared-with-the-last-sync",
                &slot.old,
                facts.record.map_or(&slot.old, |r| &r.base)
            )),
            old: None,
            took_off: TookOff::No,
            lost_sync: None,
            rules_deletes: planted_faults::fault!(
                "holon-file-sync::f57-a-line-that-is-missing-in-a-slot-counts-as-deleted",
                false,
                true
            ),
            keep_replaced: false,
            open_text: (went_back && only_in_slot(slot, &parsed, facts))
                .then(|| shown.text.clone()),
        };
    }
    let (file, accept_removal) = match job {
        Job::TakeIn(file) => (file.clone(), false),
        Job::Answer(Asked::File(file), answer) => {
            if answer_case(answer, facts).is_none() {
                return TakeCase::Wait;
            }
            match answer.choice {
                Choice::AcceptRemoval => (file.clone(), true),
                Choice::RewriteFromStore => unreachable!("a rewrite is a write"),
            }
        }
        _ => unreachable!("{job:?} is no take-in"),
    };
    let open = facts.record.and_then(|r| r.open_write.as_ref());
    let shown = match facts.disk {
        DiskSeen::Text(s) => s,
        // Cut in the middle of the open write, or not touched by it yet.
        DiskSeen::CutInLetter(s)
            if open.is_some_and(|w| {
                new_text(w).is_some_and(|new| new.starts_with(&*s.text))
                    || matches!(
                        &w.change,
                        FileChange::Exchange { expect, .. } | FileChange::Remove { expect, .. }
                            if expect.text == s.text
                    )
            }) =>
        {
            planted_faults::fault!(
                "holon-file-sync::f59-a-text-that-is-cut-in-a-letter-counts-as-cannot-be-read",
                s,
                return TakeCase::Wait
            )
        }
        // No program completes the letter any more.
        DiskSeen::CutInLetter(s)
            if planted_faults::fault!(
                "holon-file-sync::a-page-that-stays-cut-in-a-letter-is-never-refused",
                facts.cut_before == Some((s.stamp, TextHash::of(&s.text)))
                    // A refusal that saw this text proves that it stood before.
                    || planted_faults::fault!(
                        "holon-file-sync::a-refused-cut-text-is-waited-for-again-after-an-edit-of-holon",
                        facts.record.and_then(|r| r.refusal.as_ref()?.saw)
                            == Some(TextHash::of(&s.text)),
                        false
                    ),
                false
            ) && (!shows_base(facts, s)
                || facts.record.is_some_and(|r| r.being_taken_in.is_some())) =>
        {
            return TakeCase::Refuse(Cause::CutInLetter);
        }
        // No edit of a person: the write of Holon replaces it.
        DiskSeen::CutInLetter(s)
            if shows_base(facts, s)
                && facts
                    .record
                    .is_some_and(|r| r.being_taken_in.is_none() && r.refusal.is_some()) =>
        {
            return planted_faults::fault!(
                "holon-file-sync::a-refusal-stays-beside-a-cut-text-of-the-last-sync",
                TakeCase::Unrefused,
                TakeCase::Wait
            );
        }
        // After a start no change of the page is told, so no write of it comes.
        DiskSeen::Gone(_)
            if planted_faults::fault!(
                "holon-file-sync::a-record-whose-page-and-file-are-both-gone-stays-after-a-start",
                matches!(job, Job::TakeIn(_))
                    && matches!(store_page(facts.view), StorePage::Absent)
                    && matches!(page_gone(facts, false), WriteCase::Ended),
                false
            ) =>
        {
            return TakeCase::Ended;
        }
        DiskSeen::Gone(_)
            if matches!(job, Job::TakeIn(_))
                && matches!(store_page(facts.view), StorePage::Absent)
                && matches!(page_gone(facts, false), WriteCase::OweRemoval) =>
        {
            return TakeCase::OweRemoval;
        }
        // The refusal is about a text that no file has any more.
        DiskSeen::Gone(_)
            if planted_faults::fault!(
                "holon-file-sync::a-refused-file-that-is-gone-keeps-its-record",
                matches!(job, Job::TakeIn(_))
                    && facts.record.is_some_and(|r| {
                        r.only_refused() && r.refusal.as_ref().is_some_and(|x| x.saw.is_some())
                    }),
                false
            ) =>
        {
            return TakeCase::Ended;
        }
        // Also a file that is gone: only [`Job::PageLost`] deletes its page.
        _ => return TakeCase::Wait,
    };
    let older = planted_faults::fault!(
        "holon-file-sync::f30-a-take-in-does-not-compare-the-version-of-the-store",
        facts.view.older_than_known,
        false
    );
    let joined = unread_since_join(job, facts);
    let lost_the_write = older
        && planted_faults::fault!(
            "holon-file-sync::an-open-write-on-an-older-store-counts-as-written",
            true,
            false
        );
    // Before the parse: a text that is cut in its head is no page.
    if !accept_removal && let Some(new) = half_written(facts) {
        let copy = lost_the_write && !shows_text(facts, &file, new);
        return TakeCase::HalfWritten {
            shown,
            copy: copy.then(|| new.clone()),
        };
    }
    // Before the parse too: a format can refuse a blank text.
    if !accept_removal
        && planted_faults::fault!(
            "holon-file-sync::a-blank-file-takes-the-title-away",
            blanked(shown, facts),
            false
        )
    {
        return TakeCase::Refuse(Cause::Emptied);
    }
    let parsed = match parse_page(&file, &shown.text, facts) {
        Ok(p) => p,
        Err(reason) => return TakeCase::Refuse(Cause::NoPage(reason)),
    };
    let landed = landed_text(facts);
    let unsure = still_in_doubt(facts) || facts.record.is_some_and(|r| r.store.is_none());
    // Another program can have shown this text for a moment only, and no file
    // has the lines that it lacks.
    let only_adds = planted_faults::fault!(
        "holon-file-sync::a-text-whose-file-went-deletes-the-lines-that-it-lacks",
        no_file_shows_it(facts),
        false
    );
    // The user saw both texts of now and accepts that the lines go: neither an
    // open write nor an older store makes this unsure.
    if let Some(w) = open.filter(|_| !accept_removal)
        && planted_faults::fault!(
            "holon-file-sync::a-save-under-an-open-write-counts-as-a-save-after-it",
            true,
            false
        )
        && let Some(new) = new_text(w)
    {
        let expect = text_before(w, facts);
        if lost_the_write {
            return TakeCase::Take {
                file,
                shown,
                base: None,
                old: None,
                took_off: TookOff::No,
                lost_sync: planted_faults::fault!(
                    "holon-file-sync::a-line-deleted-beside-a-lost-write-comes-back-without-a-word",
                    Some(new.clone()),
                    None
                ),
                rules_deletes: planted_faults::fault!(
                    "holon-file-sync::a-lost-write-of-a-new-file-says-what-the-user-deleted",
                    expect.is_some(),
                    true
                ),
                keep_replaced: true,
                open_text: (shown.text != *new
                    && planted_faults::fault!(
                        "holon-file-sync::the-text-of-a-lost-write-is-kept-though-each-value-of-it-stands",
                        only_in_write(new, shown, facts),
                        true
                    ))
                .then(|| new.clone()),
            };
        }
        let not_begun = facts.took_off == TookOff::No && expect.as_ref() == Some(&shown.text);
        let (base, old): (Arc<str>, _) = if not_begun || shown.text == *new {
            (shown.text.clone(), None)
        } else {
            (new.clone(), expect)
        };
        if planted_faults::fault!(
            "holon-file-sync::f53-the-write-counts-as-done-without-the-compare-with-the-new-text",
            false,
            true
        ) {
            return TakeCase::Take {
                file,
                shown,
                base: Some(shown.text.clone()),
                old: None,
                took_off: TookOff::No,
                lost_sync: None,
                rules_deletes: false,
                keep_replaced: false,
                open_text: None,
            };
        }
        return TakeCase::Take {
            file,
            shown,
            base: Some(base),
            rules_deletes: old.is_some() && !unsure && !only_adds,
            old,
            took_off: facts.took_off,
            lost_sync: None,
            keep_replaced: true,
            open_text: None,
        };
    }
    let base = (landed.clone())
        .or_else(|| facts.record.and_then(synced_text))
        .filter(|_| !joined);
    let parsed_base = base
        .as_ref()
        // ALLOW(ok): the next statement leaves out a last sync that is no page
        .and_then(|t| facts.format.parse(&file, t).ok());
    // A last sync that is no page says nothing about a line.
    let base = base.filter(|_| {
        planted_faults::fault!(
            "holon-file-sync::a-last-sync-that-is-no-page-lets-an-emptied-file-in",
            parsed_base.is_some(),
            true
        )
    });
    let base_has_lines = parsed_base.is_some_and(|p| p.blocks.len() > 1);
    let store_lines = match store_page(facts.view) {
        StorePage::Here { blocks, .. } if blocks.len() > 1 => Some(blocks),
        _ => None,
    };
    let emptied = planted_faults::fault!(
        "holon-file-sync::a-file-without-lines-and-without-a-base-is-filled-again",
        base.is_none() && store_lines.is_some() && !never_had_them(facts, &file),
        false
    );
    let section = store_lines.zip(facts.line_of);
    let old = section.and_then(|(_, on)| file_of_page(on, facts));
    // Then this file is the place of the cut lines, though it shows none.
    let was_cut = planted_faults::fault!(
        "holon-file-sync::the-new-file-of-a-line-waits-after-its-old-file-cut-it",
        (section.zip(old))
            .is_some_and(|((blocks, _), old)| cut_in(&old.lines, &blocks[0].block.id)),
        false
    );
    let lines_come_later = section.is_some() && !was_cut && !facts.record.is_some_and(was_home);
    let base = if parsed.blocks.len() > 1 {
        base
    } else if planted_faults::fault!(
        "holon-file-sync::the-new-file-of-a-line-is-asked-about-before-its-lines-come",
        lines_come_later,
        false
    ) {
        return TakeCase::WaitBeside(old.map(|old| old.file.clone()));
    } else if accept_removal {
        match (base, store_lines) {
            // The user saw this page and said that its lines go.
            (None, Some(blocks)) => match render(facts.format, &file, blocks) {
                Ok(text) => Some(text),
                Err(reason) => {
                    return TakeCase::Refuse(cannot_write(facts.format, &file, blocks, reason));
                }
            },
            (base, _) => base,
        }
    } else if emptied && !joined && !was_cut || (base_has_lines && holds_base_lines(&file, facts)) {
        return TakeCase::Refuse(Cause::Emptied);
    } else {
        base
    };
    let (base, lost_sync) = if older && !accept_removal {
        let lost_sync = planted_faults::fault!(
            "holon-file-sync::a-line-that-the-file-deleted-comes-back-from-an-older-store-without-a-note",
            base,
            None
        );
        (None, lost_sync)
    } else {
        (base, None)
    };
    // The version before gave the lines of the store other values than this
    // parse of its base does: the difference is no edit in Holon.
    let base = base.filter(|_| {
        planted_faults::fault!(
            "holon-file-sync::the-text-that-the-version-before-saved-of-a-recipe-shows-edits-in-holon",
            facts.format.writes(&file) || facts.record.is_none_or(|r| r.store.is_some()),
            true
        )
    });
    TakeCase::Take {
        file,
        shown,
        base,
        old: None,
        took_off: TookOff::No,
        // Only a line with its value of the last sync goes from an older
        // store, so no text is lost in a doubt.
        rules_deletes: !joined && !only_adds && (accept_removal || lost_sync.is_some() || !unsure),
        lost_sync,
        keep_replaced: planted_faults::fault!(
            "holon-file-sync::a-text-whose-file-went-takes-a-word-away-without-a-copy",
            no_file_shows_it(facts),
            false
        ) || unsure
            && landed.is_none()
            && planted_faults::fault!(
                "holon-file-sync::f29-after-a-crash-a-replaced-text-is-not-kept",
                true,
                false
            ),
        open_text: None,
    }
}

/// The text is the one of this device from before the join, so it says nothing
/// about the lines of the joined store.
fn unread_since_join(job: &Job, facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-file-from-before-a-join-wins-over-the-joined-store",
        facts.joined && matches!(job, Job::TakeIn(_)),
        false
    )
}

/// The file was there before the first start, and the page has only the lines
/// that Holon ships, so nobody took them out of the file.
fn never_had_them(facts: &Facts<'_>, file: &FileKey) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-file-from-before-the-first-start-counts-as-emptied",
        facts.record.is_none_or(|r| matches!(r.base, Base::None))
            && matches!(store_page(facts.view), StorePage::Here { blocks, .. }
                if as_shipped(facts.format, file, blocks)),
        false
    )
}

/// The file of the text is gone, and the last file of its page too.
fn no_file_shows_it(facts: &Facts<'_>) -> bool {
    let is_gone = |home: &FileKey| {
        (facts.others.get(home)).is_some_and(|other| matches!(other.now, DiskSeen::Gone(_)))
    };
    facts.file_went
        && facts.home.is_none_or(|home| {
            planted_faults::fault!(
                "holon-file-sync::a-second-name-that-went-deletes-the-lines-that-it-lacks",
                is_gone(&home.file),
                false
            )
        })
}

pub(super) fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// The file lost all its text: a program can have emptied it before it writes
/// the new one. The text of the last sync itself is not lost.
fn blanked(shown: &Shown, facts: &Facts<'_>) -> bool {
    let base = facts.record.and_then(synced_text);
    let page_has_text = match store_page(facts.view) {
        StorePage::Here { blocks, .. } => blocks.len() > 1 || !is_blank(&blocks[0].block.title()),
        _ => false,
    };
    is_blank(&shown.text)
        && base.as_ref() != Some(&shown.text)
        && (page_has_text || base.is_some_and(|t| !is_blank(&t)))
}

/// The store does not contain the last take-in of this slot.
fn went_back(slot: &SlotRow, facts: &Facts<'_>) -> bool {
    slot.store.is_some() && facts.view.older_than_known
}

/// The slot text has a line more often than its old text and the last sync. A
/// line is its text with its id: a pasted copy of a known line is a new one. A
/// line without an id of its own is only its text.
fn slot_has_news(slot: &SlotRow, text: &Arc<str>, facts: &Facts<'_>) -> bool {
    let shown = facts.format.ids_in(text);
    let mut gone = pasted_and_gone(slot, facts).into_iter();
    if planted_faults::fault!(
        "holon-file-sync::a-line-pasted-into-the-slot-of-a-deleted-page-goes-without-a-copy",
        gone.any(|id| shown.contains(id)),
        false
    ) {
        return true;
    }
    let old = known_text(&slot.old);
    if old.as_ref() == Some(text) || store_took(text, facts) {
        return false;
    }
    // ALLOW(ok): a text that cannot be compared counts as news
    let parsed = |text: &str| facts.format.parse(&slot.file, text).ok();
    let (Some(now), Some(old)) = (parsed(text), old.and_then(|old| parsed(&old))) else {
        return true;
    };
    let base = base_now(&slot.file, &slot.page, facts).unwrap_or_default();
    let has_text =
        |b: &StoredBlock, of: &StoredBlock| lines::have_equal_fields(&b.block, &of.block);
    let times = |blocks: &[StoredBlock], line: &StoredBlock| {
        let id = &line.block.id;
        let no_id = now.without_id.contains(id) || now.seconds.contains_key(id);
        let is_line = |b: &&StoredBlock| (no_id || b.block.id == *id) && has_text(b, line);
        blocks.iter().filter(is_line).count()
    };
    now.blocks.iter().any(|b| {
        planted_faults::fault!(
            "holon-file-sync::a-pasted-line-with-the-text-of-a-line-of-the-deleted-page-is-no-news",
            times(&now.blocks, b) > times(&old.blocks, b).max(times(&base.blocks, b)),
            !old.blocks
                .iter()
                .chain(&base.blocks)
                .any(|known| has_text(known, b))
        )
    })
}

/// The file of another page came to the path just before Holon took it off, and
/// the user deleted that page in Holon. The stamp says that no program saved
/// the file since its last sync.
fn is_unwanted(shown: &Shown, facts: &Facts<'_>) -> bool {
    let last_sync = (shown.stamp, TextHash::of(&shown.text));
    planted_faults::fault!(
        "holon-file-sync::the-file-of-a-deleted-page-that-came-off-another-path-gets-a-kept-copy",
        facts.unwanted.values().any(|known| *known == last_sync),
        false
    )
}

/// An earlier try put this text into the store, and its record is not saved.
fn store_took(text: &str, facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-text-that-the-store-had-brings-a-deleted-page-back",
        facts.begun.landed
            && facts.record.and_then(|r| r.being_taken_in)
                == Some(TakenText::Known(TextHash::of(text))),
        false
    )
}

/// The page went from the store after a job saw it there beside this file.
/// Gives the text of the file at that time.
fn went_beside(page: &PageId, facts: &Facts<'_>) -> Option<TextHash> {
    let no_sync = facts.record.is_none_or(|r| matches!(r.base, Base::None));
    let (beside, text) = facts.begun.beside.as_ref()?;
    planted_faults::fault!(
        "holon-file-sync::a-page-that-goes-beside-its-first-take-in-comes-back",
        no_sync && beside == page && matches!(store_page(facts.view), StorePage::Absent),
        false
    )
    .then_some(*text)
}

/// The text names no page, and the one that was decided before it did.
pub(crate) fn slot_lost_id(slot: &SlotRow, text: &str, format: &dyn Format) -> bool {
    // ALLOW(ok): a text that does not parse has not lost its id
    let names = |text: &str| Some(format.parse(&slot.file, text).ok()?.page.is_some());
    !is_blank(text)
        && names(text) == Some(false)
        && known_text(&slot.old).and_then(|old| names(&old)) == Some(true)
}

/// The slot has a value that neither the store nor a text that Holon knew for
/// the page has.
fn only_in_slot(slot: &SlotRow, parsed: &Parsed, facts: &Facts<'_>) -> bool {
    let (file, page) = (&slot.file, &slot.page);
    let store = shown_page(facts, file, page);
    let base = base_now(file, page, facts).unwrap_or_default().blocks;
    let written = facts
        .record
        .and_then(|r| r.open_write.as_ref())
        // ALLOW(ok): less text to compare with only makes more values count as the slot's own
        .and_then(|w| facts.format.parse(file, last_text(w)).ok())
        .map_or_else(Vec::new, |p| old_blocks(file, page, &p, &base));
    let job = Job::TakeSlot(slot.name.clone());
    let (in_slot, ..) = ids_now(&job, file, parsed, facts);
    lines::has_other_value(&in_slot.blocks, &[&store, &base, &written])
}

/// The text of the open write has a value that no page of the store, not the
/// file and no other file shows. The move of a line gives no such value.
fn only_in_write(new: &str, shown: &Shown, facts: &Facts<'_>) -> bool {
    let record = facts.record.expect("an open write is in a record");
    let (file, page) = (&record.file, &record.page);
    let base = base_now(file, page, facts).unwrap_or_default().blocks;
    let blocks_of = |text: &str| {
        // ALLOW(ok): a text without lines makes the write count as the only
        // holder
        let parsed = facts.format.parse(file, text).ok()?;
        Some(old_blocks(file, page, &parsed, &base))
    };
    // A text without a parse holds no value that can be found again.
    let Some(new) = blocks_of(new) else {
        return true;
    };
    let pages = (facts.view.pages.iter())
        .filter_map(super::moved::loaded)
        .map(|blocks| {
            shown_blocks(facts.format, file, &blocks[0].block.id, blocks)
                .unwrap_or_else(|_| blocks.to_vec())
        });
    let others = super::moved::other_files(Some(page), facts);
    let held: Vec<_> = pages
        .chain(others.into_iter().filter_map(|other| other.text))
        .chain(blocks_of(&shown.text))
        .collect();
    lines::has_other_value(&new, &Vec::from_iter(held.iter().map(Vec::as_slice)))
}

/// The page is exactly the text that a take-in without a known end brought
/// from this file, so no word of it is an edit in Holon. What a line needs that
/// the file lacks now is only in the record.
fn landed_text(facts: &Facts<'_>) -> Option<Arc<str>> {
    let record = facts.record.filter(|r| r.open_write.is_none())?;
    let Some(TakenText::Known(mark)) = record.being_taken_in else {
        return None;
    };
    let StorePage::Here { blocks, .. } = store_page(facts.view) else {
        return None;
    };
    if facts.slot.is_some() || facts.view.older_than_known || !still_in_doubt(facts) {
        return None;
    }
    // ALLOW(ok): a page that its file cannot show is not the text of the file
    let text = render(facts.format, &record.file, blocks).ok()?;
    let is_marked = planted_faults::fault!(
        "holon-file-sync::an-edit-in-holon-after-a-stopped-take-in-counts-as-the-text-of-the-file",
        TextHash::of(&text) == mark,
        true
    );
    planted_faults::fault!(
        "holon-file-sync::the-text-of-a-stopped-take-in-counts-as-an-edit-in-holon",
        is_marked,
        false
    )
    .then_some(text)
}

/// [`in_doubt`], but not of a file that shows its old record.
fn still_in_doubt(facts: &Facts<'_>) -> bool {
    in_doubt(facts.record, facts.disk, facts.view)
        && !(facts.record.zip(shown(facts.disk)))
            .is_some_and(|(r, shown)| shows_old_record(facts, r, shown))
}

/// The store can hold a text of the file that neither the base nor the file
/// shows. A take-in of the same text again needs no special rule: the store
/// has the base, that text, or an edit of Holon. The text of the last sync
/// still has the lines that another take-in moved off since. And a store
/// without a change since the record was made does not have the marked text.
pub(crate) fn in_doubt(record: Option<&FileRecord>, disk: &DiskSeen, view: &StoreView) -> bool {
    let not_landed = planted_faults::fault!(
        "holon-file-sync::a-store-without-a-change-since-the-record-can-hold-the-marked-text",
        record.is_some_and(|r| {
            matches!(r.being_taken_in, Some(TakenText::Known(_)))
                && r.open_write.is_none()
                && r.store.as_ref() == Some(&view.version)
        }),
        false
    );
    if not_landed {
        return false;
    }
    match record.and_then(|r| r.being_taken_in) {
        None => false,
        Some(TakenText::NotKnown) => true,
        Some(TakenText::Known(text)) => {
            planted_faults::fault!(
                "holon-file-sync::the-same-text-again-counts-as-in-doubt",
                shown(disk).map(|s| TextHash::of(&s.text)) != Some(text),
                true
            ) && planted_faults::fault!(
                "holon-file-sync::a-stopped-take-in-of-the-text-of-the-last-sync-counts-as-in-doubt",
                (record.and_then(|r| known_text(&r.base)))
                    .is_none_or(|base| TextHash::of(&base) != text),
                true
            ) || planted_faults::fault!(
                "holon-file-sync::a-stopped-take-in-of-the-last-sync-brings-no-moved-line-back",
                shown(disk).map(|s| TextHash::of(&s.text)) != Some(text)
                    && record.is_some_and(|r| r.lines.values().any(|m| *m == LineMark::Copy)),
                false
            )
        }
    }
}

pub(crate) fn known_text(base: &Base) -> Option<Arc<str>> {
    match base {
        Base::Known { text, .. } => Some(text.clone()),
        Base::None | Base::NotKnown(_) => None,
    }
}

/// The text that the write puts into the file; `None` for a removal.
pub(crate) fn new_text(write: &OpenWrite) -> Option<&Arc<str>> {
    match &write.change {
        FileChange::New { text, .. } | FileChange::Exchange { text, .. } => Some(text),
        FileChange::Remove { .. } => None,
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    }
}

/// The last text of the file that Holon knew when the write was opened.
pub(super) fn last_text(write: &OpenWrite) -> &Arc<str> {
    match &write.change {
        FileChange::New { text, .. } | FileChange::Exchange { text, .. } => text,
        FileChange::Remove { expect, .. } => &expect.text,
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    }
}

/// The last text of the file that Holon took in, wrote, or let the user
/// discard. A removal that is open was decided on it.
pub(crate) fn synced_text(record: &FileRecord) -> Option<Arc<str>> {
    match &record.open_write {
        Some(OpenWrite {
            change: FileChange::Remove { expect, .. },
            ..
        }) => planted_faults::fault!(
            "holon-file-sync::a-discarded-edit-brings-the-page-back-after-a-stop",
            Some(expect.text.clone()),
            known_text(&record.base)
        ),
        _ => known_text(&record.base),
    }
}

/// The page had this text before the write. A new file has no text before it
/// but the one of the last sync.
fn text_before(write: &OpenWrite, facts: &Facts<'_>) -> Option<Arc<str>> {
    match &write.change {
        FileChange::Exchange { expect, .. } | FileChange::Remove { expect, .. } => {
            Some(expect.text.clone())
        }
        FileChange::New { .. } => facts.record.and_then(|r| known_text(&r.base)),
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    }
}

/// The whole text of an open write that stopped in the middle: the page shows
/// a first part of it, which holds nothing from the user. Not for a page that
/// an older store lacks, because no write would complete or remove that file.
fn half_written<'a>(facts: &Facts<'a>) -> Option<&'a Arc<str>> {
    let write = facts.record?.open_write.as_ref()?;
    if !matches!(store_page(facts.view), StorePage::Here { .. }) && !page_is_deleted(facts) {
        return None;
    }
    let shown = shown(facts.disk)?;
    let new = new_text(write)?;
    let first_part = planted_faults::fault!(
        "holon-file-sync::f58-a-first-part-of-holons-text-counts-as-an-edit-of-the-user",
        new.starts_with(&*shown.text) && shown.text != *new,
        false
    );
    // A file that ends in the middle of a letter is not the whole text of
    // before.
    let cut = matches!(facts.disk, DiskSeen::CutInLetter(_));
    (first_part && (cut || text_before(write, facts).as_ref() != Some(&shown.text))).then_some(new)
}

/// The page of the store gives exactly this text.
fn shows_text(facts: &Facts<'_>, file: &FileKey, text: &str) -> bool {
    page_hash(facts, file) == Some(TextHash::of(text))
}

fn job_file(job: &Job, facts: &Facts<'_>) -> FileKey {
    match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => file.clone(),
        Job::TakeSlot(_) => facts.slot.expect("a slot job has its slot").file.clone(),
        _ => unreachable!("{job:?} is no take-in"),
    }
}

/// A take-in would delete the last lines of the page, so the file can be the
/// first part of a save that goes on.
fn tail_is_missing(case: &TakeCase<'_>, job: &Job, facts: &Facts<'_>) -> bool {
    let TakeCase::Take {
        file,
        shown,
        base,
        old,
        lost_sync,
        ..
    } = case
    else {
        return false;
    };
    let Some(base) = base.as_ref().or(lost_sync.as_ref()) else {
        return false;
    };
    let StorePage::Here { blocks: stored, .. } = store_page(facts.view) else {
        return false;
    };
    if !matches!(job, Job::TakeIn(_)) {
        return false;
    }
    let ids = |text: &str| ids_in_page(file, text, facts);
    // A line that only the open write has never stood in the file.
    let old = old.as_ref().map(|old| ids(old));
    let last = (ids(base).into_iter()).rfind(|id| old.as_ref().is_none_or(|old| old.contains(id)));
    last.is_some_and(|last| {
        let missing = !ids(&shown.text).contains(&last);
        planted_faults::fault!(
            "holon-file-sync::a-whole-save-waits-as-if-its-last-lines-were-missing",
            missing,
            true
        ) && stored.iter().any(|b| b.block.id == last)
    })
}

/// The page and its lines; none when the text is no page.
fn ids_in_page(file: &FileKey, text: &str, facts: &Facts<'_>) -> Vec<LineId> {
    let page = facts.format.parse(file, text);
    let blocks = page.map(|page| page.blocks).unwrap_or_default();
    blocks.iter().map(|b| b.block.id.clone()).collect()
}

/// The file names another page than its last sync and shows no line of it, so
/// the id can be the first part of the old one. One that Holon knows is whole.
fn id_can_be_half(case: &TakeCase<'_>, job: &Job, facts: &Facts<'_>) -> bool {
    let (TakeCase::Take { file, shown, .. }, Job::TakeIn(_), Some(had)) =
        (case, job, facts.replaces)
    else {
        return false;
    };
    let Some(synced) = known_text(&had.base) else {
        return false;
    };
    let now = ids_in_page(file, &shown.text, facts);
    let is_known = now.first().is_some_and(|page| {
        matches!(store_page(facts.view), StorePage::Here { .. })
            || facts.stood.contains(page)
            || facts.without_file.contains_key(page)
            || facts.records.values().any(|r| r.page == *page)
    });
    if planted_faults::fault!(
        "holon-file-sync::the-file-of-a-known-page-at-another-path-waits-as-a-half-id",
        is_known,
        false
    ) {
        return false;
    }
    let shows_a_line =
        (ids_in_page(file, &synced, facts).iter().skip(1)).any(|id| now.contains(id));
    planted_faults::fault!(
        "holon-file-sync::a-file-with-another-page-waits-though-it-shows-its-old-lines",
        !shows_a_line,
        true
    )
}

fn waits_for_tail(case: &TakeCase<'_>, job: &Job, facts: &Facts<'_>) -> Option<(Stamp, TextHash)> {
    let TakeCase::Take { shown, .. } = case else {
        return None;
    };
    let text = TextHash::of(&shown.text);
    let waited = match facts.tail_before {
        Some(TailBefore::Long) => true,
        Some(TailBefore::Stood(hash)) => hash == text,
        None => false,
    };
    let half_id = || {
        planted_faults::fault!(
            "holon-file-sync::a-half-id-in-the-middle-of-a-save-is-another-page",
            id_can_be_half(case, job, facts),
            false
        )
    };
    (!waited && (tail_is_missing(case, job, facts) || half_id())).then_some((shown.stamp, text))
}

pub(super) fn take_plan(job: &Job, facts: &Facts<'_>) -> Plan {
    let case = take_case(job, facts);
    let waits = planted_faults::fault!(
        "holon-file-sync::the-last-lines-go-in-the-middle-of-a-save",
        waits_for_tail(&case, job, facts),
        None
    );
    if waits.is_some() {
        let mut plan = nothing(facts);
        plan.marks.tail_waits = waits;
        return plan;
    }
    match case {
        TakeCase::Wait => nothing(facts),
        TakeCase::WaitBeside(old) => {
            let mut plan = nothing(facts);
            plan.marks.waits_beside = old.clone();
            plan
        }
        TakeCase::Unrefused => {
            let mut plan = nothing(facts);
            plan.marks.refusal = None;
            plan
        }
        TakeCase::Ended => {
            let mut plan = nothing(facts);
            plan.marks.ends = true;
            plan
        }
        TakeCase::OweRemoval => {
            let mut plan = nothing(facts);
            plan.act = Act::OweRemoval;
            plan
        }
        TakeCase::Refuse(cause) => refused(cause, job, facts),
        TakeCase::OtherPageInSlot { shown } => {
            let mut plan = aside(shown, true, facts);
            if planted_faults::fault!(
                "holon-file-sync::a-copy-of-a-page-that-is-a-line-here-is-told-as-shown-nowhere",
                page_shows(shown, facts),
                false
            ) {
                let copy = &mut plan.copies[0];
                copy.why = Some((copy.page.clone(), WhyKept::BothStand));
            }
            if let Some(note) = put_back_page(facts).filter(|note| !plan.notes.contains(note)) {
                plan.notes.push(note);
            }
            plan
        }
        TakeCase::SlotAside { shown, copy } => aside(shown, copy, facts),
        TakeCase::HalfWritten { shown, copy } => {
            let mut plan = nothing(facts);
            plan.copies.extend(copy.map(|text| {
                let record = facts.record.expect("an open write is in a record");
                KeptCopy {
                    why: None,
                    beside: Some(record.file.clone()),
                    page: record.page.clone(),
                    text,
                    lost: Vec::new(),
                }
            }));
            plan.marks.base = Some(Base::Known {
                text: shown.text.clone(),
                stamp: Some(shown.stamp),
            });
            plan
        }
        case @ TakeCase::Take { shown, .. } => match taken(&case, job, facts) {
            Ok(plan) => plan,
            Err(_) if matches!(job, Job::TakeSlot(_)) => aside(shown, true, facts),
            Err(cause) => refused(cause, job, facts),
        },
    }
}

pub(super) fn refused(cause: Cause, job: &Job, facts: &Facts<'_>) -> Plan {
    let file = job_file(job, facts);
    let mut plan = nothing(facts);
    plan.marks.refusal = Some(Refusal {
        cause,
        saw: shown(facts.disk).map(|s| TextHash::of(&s.text)),
        names: BTreeSet::new(),
        page: refused_page(facts, &file),
    });
    plan
}

/// The plan for a slot text that the store refuses: it stays in the slot, a
/// copy of it is kept, and its row is decided.
pub(crate) fn refused_slot(facts: &Facts<'_>) -> Plan {
    let shown = shown(facts.disk).expect("a slot text that the store refused was read");
    let copy = planted_faults::fault!(
        "holon-file-sync::refused-slot-text-has-no-copy",
        true,
        false
    );
    aside(shown, copy, facts)
}

/// A file that nobody read yet, when it decides whether the page is told as put
/// back: one of the page, or the one of the slot while its record is of another
/// page.
pub(super) fn other_file_to_read(job: &Job, facts: &Facts<'_>) -> Option<FileKey> {
    let of_other = matches!(job, Job::TakeSlot(_))
        && matches!(take_case(job, facts), TakeCase::OtherPageInSlot { .. });
    let of_slot = (facts.slot.filter(|_| facts.record.is_none())).map(|slot| &slot.file);
    of_other
        .then(|| facts.other_files.iter().chain(of_slot))?
        .find(|file| !facts.others.contains_key(*file))
        .cloned()
}

/// A person gave the file that Holon wrote another name, so nobody replaced it:
/// the inode tells it from a copy.
fn was_renamed(slot: &SlotRow, facts: &Facts<'_>) -> bool {
    let inode = |base: &Base| match base {
        Base::Known { stamp, .. } => stamp.as_ref().map(|stamp| stamp.inode),
        Base::None | Base::NotKnown(_) => None,
    };
    let was = inode(&slot.old);
    let is_it = |file: &FileKey| {
        let now = facts.others.get(file).and_then(|other| shown(&other.now));
        now.is_some_and(|now| Some(now.stamp.inode) == was)
    };
    planted_faults::fault!(
        "holon-file-sync::a-copy-counts-as-the-new-name-of-the-file-that-holon-wrote",
        facts.other_files.iter().any(is_it),
        !facts.other_files.is_empty()
    )
}

/// The page of this slot has each line, each word and each value of the text
/// that a person can see. The page of the text can be a line here.
fn page_shows(shown: &Shown, facts: &Facts<'_>) -> bool {
    let slot = facts.slot.expect("a slot job has its slot");
    let Ok(Parsed {
        blocks: mut text, ..
    }) = facts.format.parse(&slot.file, &shown.text)
    else {
        return false;
    };
    let page = shown_page(facts, &slot.file, &slot.page);
    let top = &mut text[0].block;
    // Such a text declares its title, and its first line is the name of a file.
    if top.properties.contains_key(super::words::TITLE) {
        top.content = top
            .content
            .split_once('\n')
            .map_or("", |(_, body)| body)
            .into();
    }
    top.set_page(false);
    text.iter().all(|b| {
        (page.iter().find(|line| line.block.id == b.block.id))
            .is_some_and(|line| moves::has_all_of(line, b, &|name| facts.format.is_layout(name)))
    })
}

/// The look that finds the page of the slot in its file again can come after
/// this job, so the file itself says what stands there.
fn file_shows_page(slot: &SlotRow, facts: &Facts<'_>) -> bool {
    let now = facts
        .others
        .get(&slot.file)
        .and_then(|other| shown(&other.now));
    // ALLOW(ok): a text that does not parse does not show the page
    let parsed = now.and_then(|now| facts.format.parse(&slot.file, &now.text).ok());
    planted_faults::fault!(
        "holon-file-sync::the-page-of-a-slot-stands-in-a-file-that-shows-another-one",
        parsed.is_some_and(|parsed| parsed.page.as_ref() == Some(&slot.page)),
        true
    )
}

/// The user replaced the file of the page of this slot, and a write of Holon
/// put the page back there.
fn put_back_page(facts: &Facts<'_>) -> Option<LineNote> {
    let slot = facts.slot.expect("a slot job has its slot");
    let in_file = match facts.record {
        Some(r) => r.file == slot.file && r.page == slot.page,
        None => planted_faults::fault!(
            "holon-file-sync::a-page-that-stands-again-before-the-look-at-its-file-is-not-told",
            file_shows_page(slot, facts),
            false
        ),
    };
    let stands = in_file
        && planted_faults::fault!(
            "holon-file-sync::a-page-whose-file-has-another-name-is-told-as-put-back",
            !was_renamed(slot, facts),
            true
        );
    let page = shown_page(facts, &slot.file, &slot.page).into_iter().next();
    planted_faults::fault!(
        "holon-file-sync::a-page-that-holon-writes-over-the-file-of-another-one-is-not-told",
        page.filter(|_| stands),
        None
    )
    .map(|page| LineNote::PutBack {
        line: slot.page.clone(),
        seen: TextHash::of(&page.block.content),
    })
}

/// A slot text that is decided and not taken in. It stays in the slot.
fn aside(shown: &Shown, copy: bool, facts: &Facts<'_>) -> Plan {
    let slot = facts.slot.expect("a slot job has its slot");
    let mut plan = nothing(facts);
    if copy {
        plan.copies.push(KeptCopy {
            why: None,
            beside: Some(slot.file.clone()),
            page: slot.page.clone(),
            text: shown.text.clone(),
            lost: Vec::new(),
        });
    }
    plan.marks.base = Some(slot.old.clone());
    let gone = pasted_and_gone(slot, facts);
    let in_copy = planted_faults::fault!(
        "holon-file-sync::a-slot-that-is-set-aside-forgets-a-line-that-no-copy-shows",
        if copy {
            facts.format.ids_in(&shown.text)
        } else {
            BTreeSet::new()
        },
        slot.pasted.clone()
    );
    let stays = (slot.pasted.iter()).filter(|id| !(gone.contains(id) && in_copy.contains(*id)));
    plan.marks.pasted = stays.cloned().collect();
    plan
}

/// A text that came off the file of `page` lacks the line, and it was saved so
/// near to `shown` that both saves are one cut and paste.
fn cut_under_write(id: &LineId, page: &PageId, shown: &Shown, facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-line-cut-under-a-write-of-holon-stands-on-both-pages",
        (facts.holder_slots.iter())
            .any(|row| row.page == *page && cut_in_slot(row, shown, facts).contains(id)),
        false
    )
}

/// See [`moves::SlotText::cut`].
fn cut_in_slot<'a>(row: &SlotRow, shown: &Shown, facts: &Facts<'a>) -> &'a BTreeSet<LineId> {
    let apart = (row.decided.0.modified_ns).abs_diff(shown.stamp.modified_ns);
    let near = planted_faults::fault!(
        "holon-file-sync::a-copy-long-after-a-cut-under-a-write-takes-its-line-away",
        apart < moves::COPY_WAITS.as_nanos(),
        true
    );
    (facts.notes.iter().filter(|_| near))
        .find_map(|note| match note {
            LineNote::Lacking {
                by: Some(slot),
                lines,
                ..
            } if *slot == row.name => Some(lines),
            _ => None,
        })
        .unwrap_or(const { &BTreeSet::new() })
}

/// The lines of [`SlotRow::pasted`] that lived on another page and live nowhere
/// now: the slot has the last ones.
fn pasted_and_gone<'a>(slot: &'a SlotRow, facts: &Facts<'_>) -> BTreeSet<&'a LineId> {
    let gone = |id: &&LineId| {
        matches!(
            facts.view.lines.get(*id),
            Some(LineNow::Deleted | LineNow::NotHeld)
        )
    };
    slot.pasted.iter().filter(gone).collect()
}

/// [`SlotRow::pasted`] after a take-in. An old text that is not known had none
/// of the lines: one that comes back is seen, one that goes is not.
fn pasted_now(
    text: &lines::Side<'_>,
    old: Option<&[StoredBlock]>,
    facts: &Facts<'_>,
) -> BTreeSet<LineId> {
    let slot = facts.slot.expect("a slot job has its slot");
    let is_old = |id: &LineId| old.is_some_and(|old| old.iter().any(|b| b.block.id == *id));
    (text.lines().map(|l| &l.block.id))
        .filter(|id| match facts.view.lines.get(*id) {
            Some(LineNow::Elsewhere { .. }) => {
                slot.pasted.contains(*id)
                    || planted_faults::fault!(
                        "holon-file-sync::a-line-that-holon-moved-away-counts-as-pasted-into-the-slot",
                        !is_old(id),
                        true
                    )
            }
            Some(LineNow::NotLoaded | LineNow::NotReachable(_)) => slot.pasted.contains(*id),
            _ => false,
        })
        .cloned()
        .collect()
}

// Built once for each refused text, on a cold path.
#[allow(clippy::result_large_err)]
fn taken(case: &TakeCase<'_>, job: &Job, facts: &Facts<'_>) -> Result<Plan, Cause> {
    let TakeCase::Take {
        file,
        shown,
        base,
        old,
        took_off,
        lost_sync,
        rules_deletes,
        keep_replaced,
        open_text,
    } = case
    else {
        unreachable!("only a take-in has lines")
    };
    let parsed = parse_shown(file, &shown.text, facts.record, facts.format)
        .expect("take_case parsed this text");
    let page = page_for(file, facts.slot, facts.record, Some(&parsed));
    let (mut now, compared, compared_ids) = ids_now(job, file, &parsed, facts);
    if is_blank(&shown.text)
        && let StorePage::Here { blocks, .. } = store_page(facts.view)
        && planted_faults::fault!(
            "holon-file-sync::the-answer-to-a-blank-file-takes-the-title-away",
            true,
            false
        )
    {
        now.blocks[0] = blocks[0].clone();
    }
    let titles = match job {
        Job::TakeSlot(_) => None,
        _ => PathTitles::of(file, &parsed, &shown.text, facts),
    };
    let shared =
        matches!(store_page(facts.view), StorePage::Here { doc, .. } if *doc != StoreDoc::Global);
    if let Some(titles) = &titles {
        set_title(&mut now.blocks, titles.file_title(shared, facts.format));
    }
    let name_loses = !matches!(job, Job::TakeSlot(_))
        && titles.is_none()
        && planted_faults::fault!(
            "holon-file-sync::a-name-of-a-file-gives-way-to-the-one-of-holon-without-a-copy",
            outside_name_gives_way(file, &parsed, facts),
            false
        );
    let no_title = planted_faults::fault!(
        "holon-file-sync::an-edited-copy-of-a-line-gives-it-its-name",
        copy_has_no_title(file, &parsed, facts),
        false
    );
    if (name_loses || no_title)
        && base.is_none()
        && let StorePage::Here { blocks, .. } = store_page(facts.view)
    {
        set_title(&mut now.blocks, &blocks[0].block.title());
    }
    // The texts before this one were at the old path.
    let old_path = match job {
        Job::TakeSlot(_) => None,
        _ => facts.record.and_then(|r| r.base_file.as_ref()),
    };
    // A text that does not parse gives no base: no line of it is deleted.
    let blocks_of = |text: &Arc<str>| match facts.format.parse(old_path.unwrap_or(file), text) {
        Ok(mut p) => {
            if let Some(titles) = &titles {
                set_title(&mut p.blocks, titles.base_title(facts.format));
            }
            let first = lines::Known {
                given: &[],
                text: &compared,
                text_without_id: &compared_ids,
                store: &now.blocks,
                ..Default::default()
            };
            lines::with_ids(file, &page, &p, &first, false, None).blocks
        }
        Err(_) => Vec::new(),
    };
    let of_slot = matches!(job, Job::TakeSlot(_));
    let mut base_blocks = base.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let mut pasted_in = BTreeSet::new();
    if of_slot {
        let text = lines::Side::new(&now.blocks);
        pasted_in = pasted_now(&text, base_blocks.as_deref(), facts);
        let gone = pasted_and_gone(facts.slot.expect("a slot job has its slot"), facts);
        if planted_faults::fault!(
            "holon-file-sync::a-line-cut-after-its-paste-into-a-slot-is-gone-from-both-pages",
            !gone.is_empty(),
            false
        ) {
            base_blocks = base_blocks.map(|b| moves::without(&lines::Side::new(&b), &gone));
        }
    }
    let mut old_blocks = old.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let mut lost_blocks = lost_sync.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let lost_old = planted_faults::fault!(
        "holon-file-sync::a-line-that-a-lost-write-did-not-bring-counts-as-deleted",
        (lost_sync.as_ref()).and_then(|_| text_before(facts.record?.open_write.as_ref()?, facts)),
        None
    );
    let lost_old_blocks = lost_old.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let (store_blocks, doc, below) = match store_page(facts.view) {
        StorePage::Here {
            doc, blocks, below, ..
        } => (Some(blocks), doc.clone(), below),
        StorePage::Absent => (None, StoreDoc::Global, &[][..]),
        StorePage::NotNow => unreachable!("take_case waits for a page that is not loaded"),
    };
    let deleted = page_is_deleted(facts);
    let beside = went_beside(&page, facts);
    let never_edited =
        beside == Some(TextHash::of(&shown.text)) || deleted && store_took(&shown.text, facts);
    let stays_deleted = never_edited
        || deleted
            && {
                let shape = |blocks: &[StoredBlock]| -> Vec<_> {
                    let of = |b: &StoredBlock| {
                        (b.block.id.clone(), b.place.clone(), lines::fields(&b.block))
                    };
                    blocks.iter().map(of).collect()
                };
                let accepted =
                    matches!(job, Job::Answer(_, a) if a.choice == Choice::AcceptRemoval);
                // Another name of the file is no edit of its text.
                let last_sync = || {
                    let mut blocks = base_blocks.clone()?;
                    if planted_faults::fault!(
                        "holon-file-sync::a-copy-with-another-name-brings-a-deleted-page-back",
                        true,
                        false
                    ) && let Ok(here) = facts.format.parse(file, base.as_ref()?)
                    {
                        set_title(&mut blocks, &here.blocks[0].block.title());
                    }
                    // The user deleted the page without a pasted line that
                    // waits: no take-in had it, so it is an edit of the file.
                    let waits = |id: &&LineId| {
                        let marks = facts.record.filter(|_| !of_slot).map(|r| &r.lines);
                        let mark = marks.and_then(|marks| marks.get(*id));
                        planted_faults::fault!(
                            "holon-file-sync::a-pasted-line-that-waits-is-never-decided-when-its-page-was-deleted",
                            matches!(mark, Some(LineMark::Waits { was: None, .. })),
                            false
                        )
                    };
                    let undecided: BTreeSet<LineId> = (blocks.iter().map(|b| &b.block.id))
                        .filter(waits)
                        .cloned()
                        .collect();
                    let undecided = undecided.iter().collect();
                    Some(moves::without(&lines::Side::new(&blocks), &undecided))
                };
                planted_faults::fault!(
                    "holon-file-sync::an-edited-page-that-holon-deleted-loses-the-edit",
                    (accepted && now.blocks.len() == 1)
                        || (of_slot || !super::write::is_news(facts))
                            && last_sync().is_some_and(|b| shape(&b) == shape(&now.blocks)),
                    true
                )
            };
    if stays_deleted {
        let mut plan = nothing(facts);
        plan.marks.new_ids = now.new_ids;
        // They ask for this take-in, so with them it starts again without end.
        plan.marks.lines.retain(|_, mark| {
            planted_faults::fault!(
                "holon-file-sync::the-file-of-a-deleted-page-keeps-the-marks-of-its-moved-lines",
                *mark != LineMark::Copy,
                true
            )
        });
        plan.marks.base_file = None;
        plan.marks.base = Some(Base::Known {
            text: shown.text.clone(),
            stamp: Some(shown.stamp),
        });
        // Nothing compared the file with the page before the page went.
        if planted_faults::fault!(
            "holon-file-sync::the-text-of-a-file-goes-with-its-page-before-the-store-had-it",
            beside.is_some() && !facts.begun.landed,
            false
        ) {
            plan.copies.push(KeptCopy {
                why: None,
                beside: Some(file.clone()),
                page: page.clone(),
                text: shown.text.clone(),
                lost: Vec::new(),
            });
        }
        return Ok(plan);
    }
    // A page that comes back has all lines of its file, also those that nobody
    // edited: no base says that Holon deleted them.
    let comes_back = planted_faults::fault!(
        "holon-file-sync::a-page-that-comes-back-lacks-the-lines-that-nobody-edited",
        deleted,
        false
    );
    let no_marks = moves::Marks::new();
    let line_marks = (facts.record.filter(|_| !of_slot)).map_or(&no_marks, |r| &r.lines);
    let (mut others, slots) = match of_slot {
        true => (Vec::new(), Vec::new()),
        false => (
            moved::other_files(Some(&page), facts),
            moved::slot_texts(facts),
        ),
    };
    let own = facts.record.map(|record| (&now.blocks[..], record));
    moved::without_marks_of_lost_changes(&mut others, own, facts);
    // The mark was saved for a move that the store lost at a stop, so the last
    // sync says again what the user changed.
    let lost = |id: &LineId| {
        facts.record.is_some_and(|record| {
            let shown = others.iter().filter_map(|other| other.shown(facts));
            moved::mark_of_a_lost_change(id, record, [&compared, &now.blocks], shown, facts.view)
        })
    };
    let live_marks: moves::Marks = (line_marks.iter())
        .filter(|(id, mark)| {
            let has = |blocks: &[StoredBlock]| blocks.iter().any(|b| b.block.id == **id);
            planted_faults::fault!(
                "holon-file-sync::a-line-that-a-lost-move-left-on-its-page-stays-a-copy",
                **mark != LineMark::Copy
                    || !store_blocks.as_ref().is_some_and(|blocks| has(blocks))
                    || !has(&now.blocks) && !lost(id)
                    || !has(&compared),
                true
            )
        })
        // Its page was a line of another file once. No text is without its page.
        .filter(|(id, _)| {
            planted_faults::fault!(
                "holon-file-sync::the-mark-of-a-page-leaves-it-out-of-its-own-text",
                **id != page,
                true
            )
        })
        .map(|(id, mark)| (id.clone(), mark.clone()))
        .collect();
    let line_marks = &live_marks;
    let rows = match of_slot {
        true => Vec::new(),
        false => moved::rows(file, &page, facts),
    };
    let rows: Vec<moves::Holder<'_>> = (rows.iter())
        .map(|(row, base)| moves::Holder::without_file(file, &row.page, base, &row.lines))
        .collect();
    let slots: Vec<moves::SlotText<'_>> = (slots.iter())
        .map(|(text, row)| moves::SlotText {
            text: lines::Side::new(text),
            copies: &row.copies,
            cut: cut_in_slot(row, shown, facts),
        })
        .collect();
    let landed = (facts.record.filter(|_| !of_slot))
        .and_then(|r| r.open_write.as_ref())
        .and_then(new_text)
        .filter(|new| shown.text == **new || facts.took_off != TookOff::No);
    let open = landed.map_or_else(Vec::new, blocks_of);
    // The file shows the write as Holon made it: that text is the last sync.
    let done = landed == Some(&shown.text) && base.as_ref() == landed;
    let last_sync = planted_faults::fault!(
        "holon-file-sync::the-text-of-a-write-that-a-stop-left-open-is-pasted-by-the-user",
        if done { &open } else { &compared },
        &compared
    );
    let mut last_sync = moves::last_sync(last_sync, line_marks);
    let moved_off: Vec<StoredBlock> = (facts.hidden.get(&page))
        .filter(|row| !of_slot && (!row.back || store_blocks.is_none()))
        .map_or(&[][..], |row| &row.moved_off)
        .iter()
        .filter(|b| {
            let id = &b.block.id;
            matches!(facts.view.lines.get(id), Some(LineNow::Elsewhere { .. }))
                && last_sync.iter().all(|old| old.block.id != *id)
        })
        .cloned()
        .collect();
    last_sync.extend(moved_off.iter().cloned());
    last_sync = lines::in_store_order(last_sync);
    let away_base = (base_blocks.clone()).or(Some(moved_off.clone()).filter(|b| !b.is_empty()));
    let lines_here: BTreeSet<&LineId> = (store_blocks.iter())
        .flat_map(|blocks| blocks[1..].iter().map(|b| &b.block.id))
        .collect();
    // Holon took the line off the page and brought it back: the file that lacks
    // it can be without it since then.
    let not_out: BTreeSet<&LineId> = (line_marks.iter())
        .filter(|(id, mark)| **mark == LineMark::NotOut && lines_here.contains(id))
        .map(|(id, _)| id)
        .filter(|id| now.blocks.iter().all(|b| b.block.id != **id))
        .collect();
    if planted_faults::fault!(
        "holon-file-sync::a-line-that-was-not-out-counts-as-cut-from-the-file",
        !not_out.is_empty(),
        false
    ) {
        let without =
            |blocks: Vec<StoredBlock>| moves::without(&lines::Side::new(&blocks), &not_out);
        base_blocks = base_blocks.map(without);
        old_blocks = old_blocks.map(without);
        lost_blocks = lost_blocks.map(without);
        last_sync = without(last_sync);
    }
    // While this file shows the line, the old file of the line is on its way
    // out: only an unread edit in it still counts. Without the line here, the
    // old file is a file of its page.
    let shows_line = |page: &PageId| {
        planted_faults::fault!(
            "holon-file-sync::the-old-file-of-a-line-that-stands-goes-with-the-cut",
            now.blocks.iter().any(|b| b.block.id == *page),
            true
        )
    };
    others.retain(|other| {
        let h = other.holder();
        let had = last_sync.iter().chain(&open).any(|b| b.block.id == *h.page);
        planted_faults::fault!(
            "holon-file-sync::the-old-file-of-a-line-brings-back-what-the-user-cut",
            !(lines_here.contains(h.page) && had && shows_line(h.page) && h.all_taken_in()),
            true
        )
    });
    let holders: Vec<moves::Holder<'_>> = others.iter().map(|other| other.holder()).collect();
    // The old file of a line of this page goes only when this file has each of
    // its lines, so this one cannot wait for it. A line without its page here
    // waits: it is a page again. A page of a shared document cannot be one.
    let old_file_shows = |id: &LineId| {
        (holders.iter())
            .filter(|h| lines_here.contains(h.page) && (shows_line(h.page) || doc != StoreDoc::Global))
            .any(|h| {
                // The take-in of that file moves a line that the user pasted there.
                let moves = planted_faults::fault!(
                    "holon-file-sync::a-line-pasted-into-the-old-file-of-a-line-is-told-as-put-back",
                    h.has_new(id),
                    false
                );
                matches!(&h.now, moves::HolderNow::Text(text) if text.has(id)) && !moves
            })
    };
    let stays = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::the-old-file-of-a-line-deletes-a-line-that-the-newer-file-shows",
            newer_file_has(id, facts),
            false
        ) || planted_faults::fault!(
            "holon-file-sync::the-old-and-the-new-file-of-a-line-wait-for-each-other",
            old_file_shows(id),
            false
        )
    };
    let by_id = |blocks: Vec<StoredBlock>| -> BTreeMap<LineId, StoredBlock> {
        blocks
            .into_iter()
            .map(|b| (b.block.id.clone(), b))
            .collect()
    };
    let shown_store = LazyCell::new(|| {
        // Holon renders no text for a file that it only reads.
        let only_read = planted_faults::fault!(
            "holon-file-sync::a-file-that-holon-only-reads-gets-a-kept-copy-at-each-start",
            !facts.format.writes(file),
            false
        );
        let mut blocks = if only_read {
            store_blocks?.to_vec()
        } else {
            // ALLOW(ok): for a page that no file can show, `each_alone` has the
            // lines
            shown_blocks(facts.format, file, &page, store_blocks?).ok()?
        };
        if let Some(titles) = &titles {
            set_title(&mut blocks, titles.store_title());
        }
        Some(by_id(blocks))
    });
    let in_doubt = still_in_doubt(facts);
    let between = moves::Between {
        file,
        page: &page,
        text: lines::Side::new(&now.blocks),
        base: lines::Side::new(&last_sync),
        moved_off: &moved_off,
        open: lines::Side::new(&open),
        marks: line_marks,
        whole_base: if of_slot { &[] } else { &compared },
        in_doubt: !of_slot && in_doubt,
        stopped: !of_slot
            && facts.record.is_some_and(|r| {
                r.being_taken_in.is_some() && r.store.as_ref() != Some(&facts.view.version)
            }),
        by_user: !of_slot && facts.record.is_some_and(moved::saved_by_user),
        holders: &holders,
        rows: &rows,
        slots: &slots,
        view: facts.view,
        hidden: facts.hidden,
        written: facts.written,
        waited: facts.waited,
        stays: &stays,
        cut_under_write: &|id, page| cut_under_write(id, page, shown, facts),
        shown_store: &|id| shown_store.as_ref()?.get(id).cloned(),
        is_layout: &|property| facts.format.is_layout(property),
    };
    let shown_there = LazyCell::new(|| -> BTreeMap<LineId, StoredBlock> {
        let pages = facts.view.pages[1..].iter().filter_map(moved::loaded);
        let shown = pages.filter_map(|blocks| {
            let page = &blocks[0].block;
            // ALLOW(ok), ALLOW(filter_map_ok): a line of a page that no file
            // can show is taken below as the store has it
            let mut shown = shown_blocks(facts.format, file, &page.id, blocks).ok()?;
            // A format can read the title from the path, and `file` is not its
            // file.
            planted_faults::fault!(
                "holon-file-sync::a-page-has-the-title-of-the-file-that-shows-it-as-a-line",
                set_title(&mut shown, &page.title()),
                ()
            );
            Some(shown)
        });
        (shown.flatten()).map(|b| (b.block.id.clone(), b)).collect()
    });
    let held = |id: &LineId| match facts.view.lines.get(id) {
        Some(LineNow::Here(b) | LineNow::Elsewhere { block: b, .. }) => {
            Some((shown_there.get(id).cloned()).unwrap_or_else(|| (**b).clone()))
        }
        _ => None,
    };
    let fates = match of_slot {
        true => {
            let old = base_blocks.as_deref().map(lines::Side::new);
            let slot = facts.slot.expect("a slot job has its slot");
            let copies = &pasted_in | &slot.pasted;
            moved::fates_in_slot(file, &between.text, old.as_ref(), &copies, facts, &held)
        }
        false => moves::fates(&between),
    };
    pasted_in.retain(|id| {
        use moves::Fate::MovedHere;
        use moves::Fate::OwnLine;
        !matches!(fates.get(id), Some(OwnLine { .. } | MovedHere))
    });
    // That a page is a line now is no edit of its values: `lines::page_ends`.
    let held_as_line = |id: &LineId| {
        let mut line = held(id)?;
        if of_slot && fates.get(id) == Some(&moves::Fate::MovedHere) {
            line.block.set_page(false);
        }
        Some(line)
    };
    let copied = moves::copied(&between);
    let mut asks: Vec<StoreVersion> = Vec::new();
    for line in between.text.lines() {
        let version = held(&line.block.id).and_then(|store| copied.asks(line, &store));
        asks.extend(version.filter(|v| !asks.contains(v)).cloned());
    }
    let input = moved::Input::new(
        &between,
        &fates,
        &copied,
        away_base.as_deref().map(lines::Side::new).as_ref(),
        old_blocks.as_deref().map(lines::Side::new).as_ref(),
        &held_as_line,
        &|id| super::hidden::of_deleted(id, facts).is_some_and(|row| row.fields.is_empty()),
    );
    // A new word that came with a paste into a slot stands in the store on this
    // page, and nobody edited the line here: the cut deletes it.
    let from_slot = match of_slot {
        true => Vec::new(),
        false => moved::pasted_in_slots(facts),
    };
    let words_of_slot: BTreeMap<&LineId, &StoredBlock> = (from_slot.iter())
        .filter(|line| !between.text.has(&line.block.id))
        .filter_map(|line| {
            let held = shown_store.as_ref()?.get(&line.block.id)?;
            planted_faults::fault!(
                "holon-file-sync::a-new-word-pasted-into-a-slot-holds-the-line-on-its-old-page",
                lines::fields(&held.block) == lines::fields(&line.block),
                false
            )
            .then_some((&line.block.id, held))
        })
        .collect();
    let compared_with = |text: &Option<Vec<StoredBlock>>| {
        let mut out = input.base(&lines::Side::new(text.as_ref()?));
        for line in &mut out {
            if let Some(held) = words_of_slot.get(&line.block.id) {
                *line = moves::at_copy(held, line);
            }
        }
        Some(lines::in_store_order(out))
    };
    let [base_input, old_input, lost_input, lost_old_input] =
        [&base_blocks, &old_blocks, &lost_blocks, &lost_old_blocks].map(compared_with);
    let told_page = (titles.as_ref()).and_then(|titles| titles.told_page(&now.blocks[0]));
    let [base_side, old_side, lost_old_side, lost_side] = [
        &base_input,
        &old_input,
        &lost_old_input,
        if lost_input.is_some() {
            &lost_input
        } else {
            &told_page
        },
    ]
    .map(|text| text.as_deref().map(lines::Side::new));
    let file_side = lines::Side::new(&input.file);
    let file_words: BTreeSet<&str> = (input.file.iter())
        .flat_map(|b| b.block.content.split_whitespace())
        .collect();
    // What waits for another file is on its way out: the places of the other
    // lines are the ones without it.
    let new_marks: moves::Marks = (fates.iter())
        .filter_map(|(id, fate)| Some((id.clone(), fate.mark(between.marks.get(id))?)))
        .collect();
    let page_input =
        store_blocks.map(|blocks| moves::without_waiting(blocks, &between.text, &new_marks));
    let store_side = page_input.as_deref().map(lines::Side::new);
    // An id that was made is free also in a share that is not loaded
    // (`lines::free`).
    let fresh: BTreeSet<&LineId> = now
        .new_ids
        .iter()
        .map(|n| &n.id)
        .filter(|id| !now.taken.contains(*id))
        .collect();
    let store_lines: BTreeMap<LineId, LineNow> = facts
        .view
        .lines
        .iter()
        .map(|(id, line)| match line {
            LineNow::NotLoaded if fresh.contains(id) => (id.clone(), LineNow::NotHeld),
            LineNow::Deleted if comes_back || input.made_again.contains(id) => {
                (id.clone(), LineNow::NotHeld)
            }
            // Holon deletes no line of a file that it only reads.
            LineNow::Deleted
                if planted_faults::fault!(
                    "holon-file-sync::a-step-that-is-back-in-a-recipe-is-told-as-put-back",
                    facts.format.gives_id(file, id),
                    false
                ) =>
            {
                (id.clone(), LineNow::NotHeld)
            }
            _ => (id.clone(), line.clone()),
        })
        .collect();
    let each_alone = LazyCell::new(|| {
        by_id(store_blocks.map_or_else(Vec::new, |b| shown_alone(facts.format, file, b)))
    });
    let slot_texts = LazyCell::new(|| {
        facts
            .slots
            .iter()
            .filter(|row| row.changed.is_some())
            .filter_map(|row| match &row.old {
                Base::Known { text, stamp } => {
                    // The row does not say which values its user changed, so an
                    // edit in the page does not give way.
                    let later = matches!(job, Job::TakeSlot(_))
                        && stamp.is_some_and(|s| s.modified_ns > shown.stamp.modified_ns);
                    let saved_later = planted_faults::fault!(
                        "holon-file-sync::a-slot-text-goes-over-the-value-of-a-later-save",
                        later,
                        false
                    );
                    Some((blocks_of(text), saved_later))
                }
                Base::None | Base::NotKnown(_) => None,
            })
            .collect::<Vec<_>>()
    });
    let back = back_in_slots(
        job,
        &file_side,
        base_side.as_ref(),
        old_side.as_ref().filter(|_| *took_off != TookOff::Yes),
        facts,
        &blocks_of,
    );
    let as_shown = |id: &LineId| {
        (shown_store.as_ref())
            .and_then(|page| page.get(id))
            .or_else(|| shown_there.get(id))
            .cloned()
    };
    let in_slots = |id: &LineId| {
        let line = |(blocks, saved_later): &(Vec<StoredBlock>, bool)| {
            let line = blocks.iter().find(|b| b.block.id == *id)?.clone();
            Some(lines::InSlot {
                line,
                saved_later: *saved_later,
            })
        };
        slot_texts.iter().filter_map(line).collect()
    };
    let whole_page = LazyCell::new(|| store_blocks.map(lines::Side::new));
    let comes_off = |id: &LineId| {
        let (Some(line), Some(whole), Some(page)) =
            (between.text.by_id.get(id), &*whole_page, &store_side)
        else {
            return false;
        };
        planted_faults::fault!(
            "holon-file-sync::a-line-that-the-user-took-off-a-line-that-waits-stays-below-it",
            whole.by_id.get(id).is_some_and(|held| {
                !page.has(&held.place.parent)
                    && held.place.parent != page.order[0].block.id
                    && moves::taken_off(line, between.base.by_id.get(id).copied(), held)
            }),
            false
        )
    };
    let no_lines = BTreeSet::new();
    let chosen_later = match job {
        Job::TakeSlot(_) => BTreeSet::new(),
        _ => chosen_later(facts, shown),
    };
    let copied_from = (facts.older_than)
        .filter(|_| facts.line_of.is_some())
        .and_then(|last| match &last.base {
            Base::Known {
                text,
                stamp: Some(stamp),
            } if stamp.modified_ns <= shown.stamp.modified_ns => Some(blocks_of(text)),
            _ => None,
        });
    let copied_from = copied_from.as_deref().map(lines::Side::new);
    let synced = (lost_blocks.as_deref().or(base_blocks.as_deref())).map(lines::Side::new);
    let holon_moved = |id: &LineId| {
        let compared = lost_side.as_ref().or(base_side.as_ref());
        planted_faults::fault!(
            "holon-file-sync::a-line-that-holon-moved-goes-when-the-line-above-it-went-to-another-file",
            match (&synced, compared, &*whole_page) {
                (Some(base), Some(compared), Some(page)) if !of_slot => {
                    moves::holon_moved_it_off(id, base, compared, line_marks, page)
                }
                _ => false,
            },
            false
        )
    };
    let reversed: &dyn Merge = &SidesReversed(facts.merge);
    let chosen_later = (chosen_later.into_iter())
        .map(|line| {
            let slot = as_the_slot_shows_it(&line, facts, &blocks_of);
            (line, slot)
        })
        .collect();
    // Another file with the page can still show what the take-in brought.
    let alone = matches!(job, Job::TakeIn(_))
        && planted_faults::fault!(
            "holon-file-sync::a-line-of-a-hanging-take-in-goes-though-another-file-has-the-page",
            facts.other_files.is_empty(),
            true
        );
    let a_file_shows_it = planted_faults::fault!(
        "holon-file-sync::a-text-whose-file-went-takes-away-what-a-hanging-take-in-brought",
        !no_file_shows_it(facts),
        true
    );
    let brought: Vec<StoredBlock> = (facts.brought.iter())
        .filter(|_| alone && a_file_shows_it)
        .cloned()
        .collect();
    // The title of the last sync gives way to the name of the file.
    let old_title = planted_faults::fault!(
        "holon-file-sync::a-copy-with-a-new-name-keeps-the-old-title-beside-it",
        told_page.clone(),
        None
    );
    let by_take_in = !brought.is_empty();
    let mut brought = brought;
    if brought.iter().all(|b| b.block.id != page) {
        brought.extend(old_title.into_iter().flatten().filter(|_| a_file_shows_it));
        // At the last sync the old name of the file showed this title, and the
        // user gave the file another name before it went.
        let shown = old_path
            .zip(base.as_ref())
            // ALLOW(ok): a last sync that does not parse shows no old title
            .and_then(|(at, t)| facts.format.parse(at, t).ok());
        let renamed = titles
            .as_ref()
            .zip(base_blocks.as_deref())
            .filter(|(titles, base)| {
                let mut page = vec![now.blocks[0].clone()];
                set_title(&mut page, titles.base_title(facts.format));
                !a_file_shows_it
                    && (shown.as_ref())
                        .is_some_and(|p| p.blocks[0].block.title() == titles.store_title())
                    && lines::have_equal_fields(&page[0].block, &base[0].block)
            });
        brought.extend(planted_faults::fault!(
            "holon-file-sync::a-title-that-a-renamed-file-took-before-it-went-has-its-own-copy",
            renamed.map(|(_, base)| base[0].clone()),
            None
        ));
    }
    let brought = lines::Brought {
        text: lines::Side::new(&brought),
        new: (brought.iter().map(|b| &b.block.id))
            .filter(|id| **id != page && between.nobody_has(id))
            .collect(),
        by_take_in,
    };
    // Nobody knows if the person deleted a line or if Holon added it.
    let no_base = [&base_blocks, &old_blocks, &lost_blocks, &lost_old_blocks]
        .iter()
        .all(|text| text.is_none());
    // Only an older text of the file can have brought these lines.
    let of_older_text = store_blocks.filter(|_| no_base && !of_slot).map(|blocks| {
        let from_file = |b: &&StoredBlock| {
            b.block.id == page
                || planted_faults::fault!(
                    "holon-file-sync::a-step-that-an-edited-recipe-lacks-comes-back",
                    facts.format.gives_id(file, &b.block.id),
                    false
                )
        };
        Vec::from_iter(blocks.iter().filter(from_file).cloned())
    });
    let of_older_text = (of_older_text.as_deref())
        .filter(|blocks| blocks.len() > 1)
        .map(lines::Side::new);
    let rules = lines::Rules {
        // A text before the write that does not parse names no line.
        deletes: of_older_text.is_some()
            || *rules_deletes
                && old.is_some() == old_side.is_some()
                && lost_old.is_some() == lost_old_side.is_some(),
        deleted_from: planted_faults::fault!(
            "holon-file-sync::a-line-that-the-open-write-deletes-counts-as-deleted-in-the-file",
            lost_side.as_ref().or(base_side.as_ref()),
            old_side
                .as_ref()
                .or(lost_side.as_ref())
                .or(base_side.as_ref())
        )
        .or(of_older_text.as_ref()),
        keep_replaced: *keep_replaced,
        copied_from: planted_faults::fault!(
            "holon-file-sync::a-copy-of-a-line-keeps-the-last-sync-beside-the-word-that-it-adds",
            copied_from.as_ref(),
            None
        ),
        // A record without a store version: a replaced value of a known
        // base is no loss.
        before_write: (old_side.as_ref().or(lost_old_side.as_ref())).or(planted_faults::fault!(
            "holon-file-sync::a-file-that-changes-its-name-with-another-one-gets-a-kept-copy",
            base_side
                .as_ref()
                .filter(|_| !*rules_deletes && !in_doubt)
                .filter(|_| !no_file_shows_it(facts)),
            None
        )),
        brought: Some(&brought),
        old_in_doubt: *took_off == TookOff::NotKnown,
        slot: matches!(job, Job::TakeSlot(_)),
        page_saved_later: matches!(job, Job::TakeSlot(_))
            && facts.slot.is_some_and(|slot| slot.store.is_some())
            && facts
                .page_saved
                .is_some_and(|page| page.modified_ns > shown.stamp.modified_ns),
        back: facts.slot.map_or(&no_lines, |slot| &slot.back),
        chosen_later: &chosen_later,
        store_stands: planted_faults::fault!(
            "holon-file-sync::a-slot-without-an-old-text-changes-values-of-holon",
            matches!(job, Job::TakeSlot(_)) && base_side.is_none(),
            false
        ) || unread_since_join(job, facts),
        brought_back: matches!(job, Job::TakeIn(_)) && in_doubt,
        // A page or a store that lacks the first try says nothing about
        // Holon, and a store of the version of the last sync lacks it.
        by_text: &now.by_text,
        tried_before: matches!(job, Job::TakeIn(_))
            && store_blocks.is_some()
            && !facts.view.older_than_known
            && planted_faults::fault!(
                "holon-file-sync::a-store-without-a-change-since-the-mark-counts-as-an-edit",
                facts.record.and_then(|r| r.store.as_ref()) != Some(&facts.view.version),
                true
            )
            && facts.record.and_then(|r| r.being_taken_in)
                == Some(TakenText::Known(TextHash::of(&shown.text))),
        stays: &|id| stays(id) || holon_moved(id),
        shown: &as_shown,
        shown_alone: &|id| as_shown(id).or_else(|| each_alone.get(id).cloned()),
        in_slots: &in_slots,
        comes_off: &comes_off,
        is_layout: &|property| facts.format.is_layout(property),
        without_page_id: &|property, value| facts.format.without_page_id(&page, property, value),
        merge: planted_faults::fault!(
            "holon-file-sync::a-text-from-a-slot-merges-with-its-two-sides-reversed",
            facts.merge,
            if of_slot { reversed } else { facts.merge }
        ),
        now: facts.now,
    };
    let mut meaning = lines::meaning(
        &file_side,
        base_side.as_ref().filter(|_| !comes_back),
        old_side
            .as_ref()
            .filter(|_| *took_off != TookOff::Yes && !comes_back),
        store_side.as_ref(),
        &store_lines,
        below,
        &rules,
    );
    // Its base is damaged or its record is lost. A file that takes the page of
    // another one, or gets a page by its path, has no base on purpose.
    let lost_its_base = match facts.record.map(|r| &r.base) {
        None | Some(Base::None) => {
            facts.older_than.is_none() && parsed.page.as_ref() == Some(&page)
        }
        Some(_) => true,
    };
    if !of_slot
        && !facts.view.older_than_known
        && planted_faults::fault!(
            "holon-file-sync::a-copy-that-takes-a-page-names-the-lines-that-it-lacks",
            lost_its_base,
            true
        )
        // The record of the old file of a line ended with that file.
        && planted_faults::fault!(
            "holon-file-sync::the-old-file-of-a-line-names-the-lines-that-it-lacks",
            facts.line_of.is_none(),
            true
        )
        && !never_had_them(facts, file)
        && let Some(store) = store_side.as_ref().filter(|_| no_base)
    {
        let lacks = (store.lines().map(|line| &line.block.id))
            .filter(|id| **id != page && !file_side.has(id) && as_shown(id).is_some())
            .filter(|id| of_older_text.as_ref().is_none_or(|text| !text.has(id)))
            .cloned();
        meaning.lacking.extend(planted_faults::fault!(
            "holon-file-sync::a-line-that-a-file-without-a-base-lacks-comes-back-without-a-word",
            lacks.collect::<BTreeSet<_>>(),
            BTreeSet::new()
        ));
    }
    meaning.notes.extend(input.notes.iter().cloned());
    if matches!(job, Job::TakeSlot(_)) {
        meaning.notes.extend(planted_faults::fault!(
            "holon-file-sync::a-line-deleted-in-a-slot-and-moved-by-holon-stays-without-a-note",
            moved_and_lacking(&file_side, &rules, facts),
            Vec::new()
        ));
    } else {
        meaning.notes.extend(planted_faults::fault!(
            "holon-file-sync::a-cut-copy-that-the-user-types-into-stays-without-a-note",
            cut_copies_that_stay(&between, facts),
            Vec::new()
        ));
    }
    meaning.file_loses |= input.file_loses;
    // The write put these lines into the file, so a person took them out of it.
    if let (Job::TakeIn(_), Some(write), Some(store)) = (
        job,
        facts.record.and_then(|r| r.open_write.as_ref()),
        store_blocks,
    ) && let FileChange::Exchange { expect, text, .. } = &write.change
        && shown.text == expect.text
        && planted_faults::fault!(
            "holon-file-sync::a-line-deleted-after-a-stopped-write-comes-back-without-a-word",
            facts.took_off != TookOff::No,
            false
        )
    {
        let had: BTreeSet<_> = (blocks_of(&expect.text).into_iter())
            .map(|b| b.block.id)
            .collect();
        let new = blocks_of(text).into_iter().skip(1);
        let waits = |id: &LineId| matches!(fates.get(id), Some(moves::Fate::NotDeleted { .. }));
        // Another take-in moved or deleted it, so nothing came back.
        let by_a_user = |id: &LineId| {
            planted_faults::fault!(
                "holon-file-sync::a-line-of-a-stopped-write-that-went-to-a-paste-is-told-as-put-back",
                line_marks.get(id) == Some(&LineMark::Copy),
                false
            )
        };
        let told = |id: &LineId| !had.contains(id) && !waits(id) && !by_a_user(id);
        for line in new.filter(|b| told(&b.block.id)) {
            let elsewhere = match facts.view.lines.get(&line.block.id) {
                Some(LineNow::Elsewhere { block, .. }) => Some(&**block),
                _ => None,
            };
            let here = store.iter().find(|b| b.block.id == line.block.id);
            if let Some(stands) = here.or(elsewhere) {
                meaning.notes.push(LineNote::PutBack {
                    line: line.block.id,
                    seen: TextHash::of(&stands.block.content),
                });
            }
        }
    }
    // The first take-in of another new file of the page deleted the line, and
    // not the user in Holon.
    if let Some(row) = facts.no_file.filter(|row| {
        matches!(job, Job::TakeIn(_))
            && planted_faults::fault!(
                "holon-file-sync::a-line-that-a-stopped-new-file-deleted-is-told-as-deleted-in-holon",
                row.page == page,
                false
            )
    }) {
        meaning.notes.retain(|note| {
            !matches!(note, LineNote::Overruled { line, what: Overruled::Life }
                if planted_faults::fault!(
                    "holon-file-sync::a-line-that-holon-deleted-is-back-from-a-new-file-without-a-note",
                    row.lines.get(line) == Some(&LineMark::Copy),
                    true
                ))
        });
    }
    let mut pages_that_lose = Vec::new();
    let mut same_word = (meaning.same_word.take()).map(|line| (page.clone(), line));
    let old_files = moved::other_files(Some(&page), facts);
    for away in &input.away {
        let id = &away.line.block.id;
        let Some(LineNow::Elsewhere { page, block }) = facts.view.lines.get(id) else {
            unreachable!("{id} lives on another page")
        };
        let same_text = |was: &StoredBlock| {
            planted_faults::fault!(
                "holon-file-sync::a-pasted-line-that-the-person-typed-over-counts-as-untouched",
                lines::fields(&was.block) == lines::fields(&away.line.block),
                true
            )
        };
        // Its old file has this very text as its last sync: the user typed
        // nothing.
        let untouched = of_slot
            && !facts.view.older_than_known
            && planted_faults::fault!(
                "holon-file-sync::a-line-pasted-under-a-write-of-holon-goes-over-a-word-of-holon",
                (old_files.iter()).any(|other| other.holder().synced(id).is_some_and(same_text)),
                false
            );
        let base = away.base.as_ref().or(untouched.then_some(&away.line));
        let old = away.old.as_ref();
        let values = lines::meaning_elsewhere(&away.line, base, old, block, &rules);
        let mut writes = values.writes.clone();
        writes.retain(|write| {
            !matches!(write, BlockWrite::SetField { field, .. }
                if facts.format.is_layout(field.as_str()))
        });
        if planted_faults::fault!(
            "holon-file-sync::a-page-that-the-file-shows-as-a-line-stays-a-page",
            page == id && fates.get(id) == Some(&moves::Fate::MovedHere),
            false
        ) {
            let (expect, write) = lines::page_ends(block);
            meaning.expects.push(expect);
            meaning.writes.push(write);
        }
        if planted_faults::fault!(
            "holon-file-sync::a-word-typed-in-the-file-of-another-page-is-not-taken-in",
            true,
            false
        ) {
            meaning.writes.extend(values.writes);
            meaning.expects.extend(values.expects);
        }
        meaning.notes.extend(values.notes);
        // The base is not given when the store is older.
        if planted_faults::fault!(
            "holon-file-sync::a-line-that-holon-moved-ends-its-note-when-the-store-is-older",
            !between.untyped(&away.line),
            true
        ) {
            meaning.touched.extend(values.touched);
        }
        meaning.file_loses |= values.file_loses;
        same_word = same_word.or(planted_faults::fault!(
            "holon-file-sync::a-word-that-both-sides-changed-on-another-page-is-not-told",
            values.same_word.map(|line| (page.clone(), line)),
            None
        ));
        let word_goes = away.moved_on && {
            planted_faults::fault!(
                "holon-file-sync::an-older-text-that-takes-no-word-away-has-a-kept-copy",
                lines::goes_after(
                    std::slice::from_ref(block),
                    |_| Some((**block).clone()),
                    &writes
                ),
                true
            )
        };
        let had_all = planted_faults::fault!(
            "holon-file-sync::a-page-that-is-a-line-again-has-a-copy-of-what-its-file-had",
            page == id && super::words::went_with_its_file(page, facts, &writes),
            false
        );
        if (values.store_loses || word_goes) && !had_all {
            let mut pages = facts.view.pages[1..].iter().filter_map(moved::loaded);
            let blocks = pages.find(|blocks| blocks[0].block.id == *page);
            let blocks = blocks.expect("the job waits for each page of a line");
            let rendered = super::words::whole_page(facts.format, file, blocks)
                .map_err(|reason| cannot_write(facts.format, file, blocks, reason))?;
            let copy = KeptCopy {
                why: None,
                beside: Some(file.clone()),
                page: page.clone(),
                text: rendered.text.into(),
                lost: rendered.losses,
            };
            if !pages_that_lose.contains(&copy) {
                pages_that_lose.push(copy);
            }
        }
    }
    // Without a base the file goes over the line, and the note says that the
    // text of Holon stands.
    let loses = |id: &LineId| {
        held(id).is_some_and(|line| {
            let now = |_: &LineId| Some(line.clone());
            lines::goes_after(std::slice::from_ref(&line), now, &meaning.writes)
        })
    };
    meaning.notes.retain(|note| {
        !matches!(note, LineNote::Overruled { line, what: Overruled::OldText }
        if planted_faults::fault!(
            "holon-file-sync::a-line-that-loses-a-word-is-told-as-the-one-that-stands",
            loses(line),
            false
        ))
    });
    // What Holon changed can be a change that the lost end of an older record
    // knew: what the file shows of it goes to a kept copy.
    let doubt = matches!(job, Job::TakeIn(_)) && saved_after_the_record(facts, shown);
    let (for_safety, both_stand) = if doubt {
        let mut stand = input.file.clone();
        stand.retain(|line| !new_marks.contains_key(&line.block.id));
        let now = |id: &LineId| as_shown(id).or_else(|| each_alone.get(id).cloned());
        let base = base_blocks.as_deref().unwrap_or_default();
        (
            planted_faults::fault!(
                "holon-file-sync::what-goes-from-a-file-saved-after-its-record-has-no-copy",
                lines::goes_after(&stand, now, &meaning.writes),
                false
            ),
            planted_faults::fault!(
                "holon-file-sync::a-copy-for-safety-is-told-as-a-text-that-went",
                !meaning.file_loses && !lines::more_goes_after(&stand, base, now, &meaning.writes),
                false
            ),
        )
    } else {
        (false, false)
    };
    meaning.file_loses |= for_safety;
    if let (Some(blocks), Some(seen)) = (store_blocks, &page_input)
        && seen.len() < blocks.len()
    {
        moved::on_the_whole_page(blocks, below, &mut meaning.writes, &mut meaning.expects);
    }
    let removed = planted_faults::fault!(
        "holon-file-sync::a-page-that-comes-back-after-its-file-was-removed-has-no-note",
        store_blocks.is_none()
            && facts.removed.contains(&page)
            && super::hidden::of_deleted(&page, facts).is_none(),
        false
    );
    // A record without a store version proves no deletion, but it names the
    // page.
    let gone_since_the_record = planted_faults::fault!(
        "holon-file-sync::a-page-of-a-record-without-a-store-version-comes-back-without-a-note",
        store_blocks.is_none()
            && !facts.view.older_than_known
            && facts.record.is_some_and(|r| {
                r.page == page && r.store.is_none() && matches!(r.base, Base::Known { .. })
            }),
        false
    );
    // The text of the copy was never synced, but the file that went had the
    // page.
    let gone_since_the_home = planted_faults::fault!(
        "holon-file-sync::a-copy-brings-a-deleted-page-back-without-a-note",
        store_blocks.is_none()
            && facts.record.is_some_and(|r| r.base == Base::None)
            && (facts.home.and_then(|home| home.record.as_ref()))
                .is_some_and(|r| r.page == page && matches!(r.base, Base::Known { .. })),
        false
    );
    // The store proves no deletion to the record, but it had the page at the
    // start. It lacked what only the file has, so the page lives.
    let gone_since_the_start = planted_faults::fault!(
        "holon-file-sync::a-page-deleted-in-an-older-store-comes-back-without-a-note",
        store_blocks.is_none() && facts.view.older_than_known && facts.stood.contains(&page),
        false
    );
    // The first try made the page, so nothing in the store tells it any more.
    let brought_back =
        facts.begun.brings_back || facts.hidden.get(&page).is_some_and(|row| row.back);
    let lives_on = planted_faults::fault!(
        "holon-file-sync::a-page-that-lives-on-after-a-failed-change-has-no-note",
        store_blocks.is_some()
            && brought_back
            && facts.record.is_some_and(|r| r.being_taken_in.is_some()),
        false
    );
    if (deleted
        || removed
        || gone_since_the_record
        || gone_since_the_home
        || gone_since_the_start
        || beside.is_some()
        || lives_on)
        && planted_faults::fault!(
            "holon-file-sync::a-page-that-comes-back-from-its-file-has-no-note",
            true,
            false
        )
    {
        meaning.notes.push(page_lives(&page));
    }
    // Its base lacks a line that only the first try made.
    if matches!(job, Job::TakeIn(_))
        && in_doubt
        && !*rules_deletes
        && !comes_back
        && let Some(store) = &store_side
        && planted_faults::fault!(
            "holon-file-sync::a-line-that-only-the-first-try-made-comes-back-without-a-note",
            true,
            false
        )
    {
        let made = facts.begun.made.iter();
        let stays = made.filter(|id| **id != page && !file_side.has(id) && store.has(id));
        meaning.lacking.extend(stays.cloned());
        // Before a stop the first try was in another memory. A line that the
        // user just made in Holon cannot be told from its lines.
        if base_side.is_some()
            && facts.begun.made.is_empty()
            && !facts.begun.landed
            && planted_faults::fault!(
                "holon-file-sync::a-line-that-a-stopped-take-in-made-comes-back-without-a-note",
                true,
                false
            )
        {
            let stays = store
                .lines()
                .map(|b| &b.block.id)
                .filter(|id| between.nobody_has(id));
            meaning.lacking.extend(stays.cloned());
        }
    }
    if matches!(job, Job::TakeIn(_))
        && !comes_back
        && let Some(store) = &store_side
        && planted_faults::fault!(
            "holon-file-sync::a-line-whose-move-never-reached-the-store-comes-back-without-a-note",
            true,
            false
        )
    {
        let stays = store
            .lines()
            .map(|b| &b.block.id)
            .filter(|id| between.left_for_nowhere(id));
        meaning.lacking.extend(stays.cloned());
    }
    // The page lost its file in a doubt, see `NoFile::doubt`.
    let no_version = facts.record.is_some_and(|r| {
        r.being_taken_in == Some(TakenText::NotKnown)
            && planted_faults::fault!(
                "holon-file-sync::a-move-is-told-as-one-in-doubt-beside-a-known-version",
                r.store.is_none(),
                true
            )
    });
    if matches!(job, Job::TakeIn(_))
        && planted_faults::fault!(
            "holon-file-sync::a-line-goes-to-the-page-of-a-store-of-unknown-age-without-a-note",
            no_version,
            false
        )
    {
        let there = moves::moves_in_doubt(&between, &fates);
        meaning
            .notes
            .extend(there.into_iter().map(|(page, lines)| LineNote::Lacking {
                page,
                by: None,
                lines,
            }));
    }
    let lost_title = titles
        .as_ref()
        .filter(|_| !shared)
        .and_then(|titles| titles.lost_title(facts.format))
        .map(String::from);
    let marked = facts.record.filter(|r| r.being_taken_in.is_some());
    // The first try took the title, so the store does not have it any more.
    let taken_before = marked.and_then(|r| {
        let before_a_stop = (r.old_title.as_ref()).filter(|title| {
            !matches!(job, Job::TakeSlot(_))
                && store_blocks.is_some_and(|blocks| blocks[0].block.title() != **title)
        });
        (facts.begun.old_title.as_ref()).or(before_a_stop).cloned()
    });
    let old_title = planted_faults::fault!(
        "holon-file-sync::a-title-that-no-file-shows-goes-without-a-note",
        lost_title.or(taken_before),
        None
    );
    meaning
        .notes
        .extend(old_title.clone().map(|title| LineNote::OldTitle {
            page: page.clone(),
            title,
        }));
    // UNSEENNEWNAME1987: the file can be the renamed one with words taken out,
    // or an older copy.
    let lacks_words = |b: &StoredBlock| {
        let there = |word| file_words.contains(word);
        !b.block.content.split_whitespace().all(there)
    };
    let unseen = planted_faults::fault!(
        "holon-file-sync::a-file-without-a-row-that-lacks-words-after-a-start-has-no-copy",
        matches!(job, Job::TakeIn(_))
            && facts.first_look
            && facts.older_than.is_none()
            && facts.home.is_some_and(|home| {
                home.file != *file
                    && home
                        .record
                        .as_ref()
                        .is_some_and(|r| r.page == page && matches!(r.base, Base::Known { .. }))
            }),
        false
    );
    // Beside an open write the base is what Holon began to write.
    let synced = planted_faults::fault!(
        "holon-file-sync::a-word-that-only-an-open-write-has-is-one-that-an-unseen-file-lacks",
        old_blocks.as_ref().or(base_blocks.as_ref()),
        base_blocks.as_ref()
    );
    let mut last = synced.cloned().filter(|_| unseen);
    // Another name of the file is no edit of its text.
    if let (Some(titles), Some(last)) = (&titles, &mut last)
        && planted_faults::fault!(
            "holon-file-sync::the-old-name-of-a-file-without-a-row-counts-as-a-word-that-it-lacks",
            true,
            false
        )
    {
        set_title(last, titles.file_title(shared, facts.format));
    }
    let lost_line = last.iter().flatten().any(lacks_words);
    // The file is the only source of a page that Holon does not write.
    meaning.store_loses &= planted_faults::fault!(
        "holon-file-sync::a-recipe-that-was-edited-beside-an-old-store-is-refused",
        facts.format.writes(file),
        true
    );
    let mut copies = Vec::new();
    if meaning.store_loses
        && let Some(blocks) = store_blocks
    {
        let rendered = super::words::whole_page(facts.format, file, blocks)
            .map_err(|reason| cannot_write(facts.format, file, blocks, reason))?;
        copies.push(KeptCopy {
            why: None,
            beside: Some(file.clone()),
            page: page.clone(),
            text: rendered.text.into(),
            lost: rendered.losses,
        });
    }
    let base_goes = input.base_loses || lost_line;
    let nothing_else_went = copies.is_empty()
        && pages_that_lose.is_empty()
        && !name_loses
        && planted_faults::fault!(
            "holon-file-sync::a-copy-beside-one-with-a-word-of-the-last-sync-says-both-stand",
            !base_goes,
            true
        );
    // One copy beside the file is enough to keep its name.
    if meaning.file_loses || name_loses && !meaning.store_loses {
        copies.push(KeptCopy {
            why: match same_word {
                // A title that both sides changed is no line.
                Some((page, line)) => {
                    let line = (line != page).then_some(line);
                    Some((page, WhyKept::SameWord(line)))
                }
                None => {
                    (both_stand && nothing_else_went).then(|| (page.clone(), WhyKept::BothStand))
                }
            },
            beside: Some(file.clone()),
            page: page.clone(),
            text: shown.text.clone(),
            lost: Vec::new(),
        });
    }
    if base_goes {
        let text = (facts.record.and_then(|r| known_text(&r.base)))
            .expect("a line of the last sync is missing");
        copies.push(KeptCopy {
            why: None,
            beside: Some(file.clone()),
            page: page.clone(),
            text,
            lost: Vec::new(),
        });
    }
    if let Some(text) = open_text {
        copies.push(KeptCopy {
            why: None,
            beside: Some(file.clone()),
            page: page.clone(),
            text: text.clone(),
            lost: Vec::new(),
        });
    }
    let mut copies = planted_faults::fault!(
        "holon-file-sync::f15-the-side-that-loses-is-not-kept",
        copies,
        Vec::new()
    );
    copies.extend(pages_that_lose);
    let around = moves::around_moves(&between, &fates);
    meaning.notes.extend(around.notes.iter().cloned());
    let along = around.along.clone();
    meaning
        .notes
        .extend(moved::below_themselves(&between, &fates, &along));
    // A paste answers a note about its line, also one onto the page where the
    // line lives.
    let known_base = base_side.is_some();
    let pasted = (fates.iter()).filter(|(id, fate)| match fate {
        moves::Fate::MovedHere => true,
        moves::Fate::OwnFile { base: None } => planted_faults::fault!(
            "holon-file-sync::a-line-that-is-pasted-back-onto-its-page-keeps-its-note",
            known_base && !between.open.has(id),
            false
        ),
        _ => false,
    });
    planted_faults::fault!(
        "holon-file-sync::a-line-that-was-put-back-keeps-its-note-when-it-is-pasted",
        meaning.touched.extend(pasted.map(|(id, _)| id.clone())),
        ()
    );
    let notes = merged_notes(
        facts.notes,
        &meaning,
        &file_side,
        (&page, facts.slot.map(|slot| &slot.name)),
    );
    let over = facts
        .slot
        .filter(|slot| {
            let taken_before = planted_faults::fault!(
                "holon-file-sync::only-a-second-text-of-a-slot-names-the-words-that-it-went-over",
                true,
                slot.store.is_some()
            );
            matches!(job, Job::TakeSlot(_)) && taken_before && !meaning.store_loses
        })
        .into_iter()
        .flat_map(|_| &meaning.writes)
        .filter_map(|write| match write {
            BlockWrite::SetField {
                block,
                field,
                value,
            } => {
                let was = meaning.expects.iter().find_map(|expect| match expect {
                    Expect::Field {
                        block: b,
                        field: f,
                        value,
                    } if b == block && f == field => Some(value.as_ref()),
                    _ => None,
                });
                planted_faults::fault!(
                    "holon-file-sync::a-slot-names-each-line-that-it-changed",
                    was.is_none_or(|was| lines::lacks_one(&[value.as_ref()], &[was])),
                    true
                )
                .then(|| (block.clone(), shown.stamp.modified_ns))
            }
            _ => None,
        })
        .collect();
    let over = planted_faults::fault!(
        "holon-file-sync::a-slot-text-does-not-name-the-words-that-it-went-over",
        over,
        BTreeMap::new()
    );
    let page_again = page_again(job, &page, &meaning.writes, &holders, facts);
    if let (Some(_), Some(line)) = (page_again, store_blocks.map(|blocks| &blocks[0])) {
        let (expect, write) = lines::as_page(line, true);
        meaning.expects.extend([
            expect,
            Expect::Place {
                block: page.clone(),
                place: line.place.clone(),
            },
        ]);
        meaning.writes.extend([
            write,
            BlockWrite::Move {
                block: page.clone(),
                place: now.blocks[0].place.clone(),
            },
        ]);
    }
    let nothing_to_write =
        meaning.writes.is_empty() && around.before.is_empty() && around.after.is_empty();
    let act = if nothing_to_write {
        Act::Nothing
    } else {
        let expects = planted_faults::fault!(
            "holon-file-sync::f1-apply-does-not-compare-the-expected-values",
            meaning.expects,
            Vec::new()
        );
        let change = moves::store_change(facts.view, around, meaning.writes, expects);
        let expects = change.expects.into_iter();
        Act::Store(StoreChange {
            doc: doc.clone(),
            expects: expects.map(|(_, e)| (doc.clone(), e)).collect(),
            writes: change.writes,
        })
    };
    let writes = match &act {
        Act::Store(change) => &change.writes[..],
        _ => &[],
    };
    let gone = moved::deleted(facts.view, writes);
    let written = moved::written(&now.blocks, writes);
    let mut told = moved::forgotten(facts.view, &gone, &holders);
    let unsaved = moved::forgotten_unsaved(&gone, facts);
    let forget = [moved::marked(told.clone(), facts), unsaved.clone()].concat();
    let told_unsaved = moved::told_unsaved(&holders, &fates, &along, facts);
    for (file, marks) in moves::told_others(&between, &holders, &fates, &along) {
        // A file without a record has no last sync that can be older than its
        // text.
        if planted_faults::fault!(
            "holon-file-sync::a-new-file-hears-that-a-stopped-take-in-made-its-line-older",
            facts.others[file].record.is_some(),
            true
        ) {
            told.entry(file).or_default().extend(marks);
        }
    }
    if of_slot {
        told.extend(moved::told_by_slot(&old_files, &fates));
    }
    // Else the take-in of that file puts the line back.
    if let Some(on) = page_again.filter(|on| on.synced(&page).is_some()) {
        planted_faults::fault!(
            "holon-file-sync::the-file-that-lacks-a-line-does-not-hear-that-it-is-a-page-again",
            {
                let below = store_blocks.iter().flat_map(|blocks| &blocks[1..]);
                let waits = below.map(|b| &b.block.id).filter(|id| cut_in(on.marks, id));
                let marks = told.entry(on.file).or_default();
                marks.extend(waits.chain([&page]).map(|id| (id.clone(), LineMark::Copy)));
            },
            ()
        );
    }
    let rows_learn = planted_faults::fault!(
        "holon-file-sync::a-page-without-a-file-does-not-hear-that-its-line-went-to-another-file",
        moved::rows_learn(&between, |row| {
            let holder = std::slice::from_ref(row);
            let told = moves::told_others(&between, holder, &fates, &along);
            told.into_values().flatten().collect()
        }),
        BTreeMap::new()
    );
    let mut forget_rows = planted_faults::fault!(
        "holon-file-sync::a-page-without-a-file-does-not-hear-that-its-line-was-deleted",
        moved::rows_learn(&between, |row| {
            let forgotten = moved::forgotten(facts.view, &gone, std::slice::from_ref(row));
            forgotten.into_values().flatten().collect()
        }),
        BTreeMap::new()
    );
    // After a stop, the next new file of that page can show the line again:
    // that is a paste, and not the old text.
    let went = planted_faults::fault!(
        "holon-file-sync::a-page-without-a-file-hears-of-a-line-that-went-only-after-the-store-change",
        rows_learn.clone(),
        BTreeMap::new()
    );
    for (page, mut marks) in went {
        marks.retain(|_, mark| *mark == LineMark::Copy);
        if !marks.is_empty() {
            forget_rows.entry(page).or_default().extend(marks);
        }
    }
    let mut forget_rows: Vec<NoFile> = (forget_rows.into_iter())
        .map(|(page, marks)| {
            let mut row = facts.without_file[&page].clone();
            row.lines.extend(marks);
            row
        })
        .collect();
    if let Some(row) = facts.no_file.filter(|row| !of_slot && row.page == page) {
        let holder = moves::Holder::without_file(file, &page, &last_sync, line_marks);
        let lines = moves::forgotten_by_own_row(facts.view, &gone, &holder);
        let lines: Vec<LineId> = lines.into_values().flatten().collect();
        if !lines.is_empty() {
            let mut row = row.clone();
            (row.lines).extend(lines.into_iter().map(|id| (id, LineMark::Copy)));
            forget_rows.push(row);
        }
    }
    let owes = facts.record.map(|r| r.owes.clone()).unwrap_or_default();
    let owes = with_follows(owes, facts.format, file, &shown.text);
    let owes = planted_faults::fault!(
        "holon-file-sync::f37-owes-is-not-in-the-record",
        owes,
        BTreeSet::new()
    );
    let mut lines: moves::Marks = (line_marks.iter())
        .filter(|(id, mark)| {
            let stays = match mark {
                LineMark::Copy | LineMark::Waits { .. } => false,
                LineMark::CutCopy => {
                    moves::cut_copy(&between.base, line_marks, &between.text, id).is_some()
                }
                LineMark::ReadOnly | LineMark::NotOut => true,
            };
            let is_out = planted_faults::fault!(
                "holon-file-sync::a-take-in-leaves-the-mark-of-a-line-that-is-back-on-the-page",
                **mark == LineMark::NotOut && lines_here.contains(id),
                false
            );
            stays && !is_out && between.text.has(id)
        })
        .map(|(id, mark)| (id.clone(), mark.clone()))
        .collect();
    lines.extend(new_marks);
    let base_text = match job {
        Job::TakeSlot(_) => slot_old(facts, file, &now.blocks, base_blocks.as_deref(), shown),
        _ => shown.text.clone(),
    };
    // A save without a change is no later save of the values.
    let base_stamp = match facts.slot.map(|slot| &slot.old) {
        Some(Base::Known { text, stamp })
            if planted_faults::fault!(
                "holon-file-sync::a-slot-text-that-is-saved-again-counts-as-a-later-save",
                *text == base_text,
                false
            ) =>
        {
            *stamp
        }
        _ => Some(shown.stamp),
    };
    // An edit does not free the path that the file still waits for.
    let waits_for_name = facts.record.filter(|r| {
        r.base_file.is_none()
            && planted_faults::fault!(
                "holon-file-sync::an-edit-ends-the-wait-of-a-file-for-its-name",
                refused_name(r).is_some(),
                false
            )
    });
    let (refusal, waits) = waits_for_name.map_or((None, Vec::new()), |r| {
        let path = r.waits.iter().filter(|w| matches!(w.row, Row::FreePath(_)));
        let refusal = r.refusal.clone().map(|refusal| Refusal {
            page: match refusal.cause {
                Cause::DiskRefuses(_) => Some(TextHash::of(&base_text)),
                _ => refusal.page,
            },
            ..refusal
        });
        (refusal, path.cloned().collect())
    });
    Ok(Plan {
        copies,
        act,
        marks: Marks {
            written,
            base_file: None,
            old_title,
            lines,
            new_ids: now.new_ids.iter().chain(&input.new_ids).cloned().collect(),
            back,
            pasted: pasted_in,
            over,
            refusal,
            waits: [waits, moved::waits(&fates, &holders, facts)].concat(),
            forget,
            forget_rows,
            others: planted_faults::fault!(
                "holon-file-sync::the-marks-in-the-records-of-other-files-are-not-saved",
                [moved::marked(told, facts), unsaved, told_unsaved].concat(),
                Vec::new()
            ),
            rows_learn,
            owes,
            base: Some(Base::Known {
                text: base_text,
                stamp: base_stamp,
            }),
            ..Marks::default()
        },
        notes,
        // No line is deleted because a slot lacks it.
        met: if of_slot {
            BTreeSet::new()
        } else {
            meaning.met
        },
        asks,
    })
}

/// The take-in of this file saw that the line was cut from it, and the line
/// waits.
pub(crate) fn cut_in(marks: &moves::Marks, line: &LineId) -> bool {
    matches!(marks.get(line), Some(LineMark::Waits { was: Some(_), .. }))
}

/// The file showed its page once. A refusal, or a first take-in without an end,
/// leaves a record too.
fn was_home(record: &FileRecord) -> bool {
    planted_faults::fault!(
        "holon-file-sync::every-record-counts-as-a-home",
        !record.only_refused(),
        true
    )
}

/// The old file of a line stands: the line is a page again, also while another
/// file shows it. The file of the page that has the line. With a file that
/// was its home, and no cut, somebody made the page a line in Holon: it stays
/// one.
fn page_again<'h, 'a>(
    job: &Job,
    page: &PageId,
    writes: &[BlockWrite],
    holders: &'h [moves::Holder<'a>],
    facts: &Facts<'_>,
) -> Option<&'h moves::Holder<'a>> {
    let on = facts.line_of?;
    let holder = holders.iter().find(|h| h.page == on)?;
    let of_page = (facts.records.values().map(|r| &**r)).filter(|r| r.page == *page);
    let came_back = matches!(job, Job::TakeIn(_))
        && !facts.text_went
        && !facts.view.older_than_known
        && planted_faults::fault!(
            "holon-file-sync::a-line-that-is-cut-beside-its-old-file-is-a-page-again",
            cut_in(holder.marks, page) || !(facts.record.into_iter()).chain(of_page).any(was_home),
            true
        );
    // shortcut: a page of a shared document, and an old file with other tags
    // than the line, stay a line. Upgrade when a page moves between documents.
    let stays = matches!(store_page(facts.view), StorePage::Here { doc, .. } if *doc != StoreDoc::Global)
        || writes.iter().any(|write| {
            matches!(write, BlockWrite::SetField { block, field: BlockWriteField::Tags, .. }
                if block == page)
        });
    (came_back
        && !stays
        && planted_faults::fault!(
            "holon-file-sync::a-line-whose-old-file-came-back-first-stays-a-line",
            true,
            false
        )
        && planted_faults::fault!(
            "holon-file-sync::a-line-is-no-page-again-while-another-file-shows-it",
            true,
            (holders.iter()).all(|h| !h.shows(page) && !h.names_unread(page) && !h.open.has(page))
        ))
    .then_some(holder)
}

/// A page of the store as its file would show it.
pub(super) fn shown_blocks(
    format: &dyn Format,
    file: &FileKey,
    page: &PageId,
    blocks: &[StoredBlock],
) -> Result<Vec<StoredBlock>, Reason> {
    let parsed = render(format, file, blocks).and_then(|text| format.parse(file, &text))?;
    Ok(read_back(file, page, &parsed, blocks).blocks)
}

/// The text that `blocks` give, with their ids. A format has kinds of lines
/// whose id it never writes: such a line is the one with its values.
pub(super) fn read_back(
    file: &FileKey,
    page: &PageId,
    parsed: &Parsed,
    blocks: &[StoredBlock],
) -> lines::WithIds {
    let known = lines::Known {
        text: planted_faults::fault!(
            "holon-file-sync::a-line-whose-id-the-format-never-writes-counts-as-lost",
            blocks,
            &[]
        ),
        ..Default::default()
    };
    lines::with_ids(file, page, parsed, &known, false, None)
}

/// The page as its file would show it with this line only.
pub(super) fn only_line(
    format: &dyn Format,
    file: &FileKey,
    page: &StoredBlock,
    line: &StoredBlock,
) -> Result<Vec<StoredBlock>, Reason> {
    let id = &page.block.id;
    let mut line = line.clone();
    line.block.parent_id = id.clone();
    line.place = Place {
        parent: id.clone(),
        after: None,
    };
    shown_blocks(format, file, id, &[page.clone(), line])
}

/// Why this page of Holon has no text. Names the first line that has none
/// alone; lines that only fail together leave the reason of the format.
pub(super) fn cannot_write(
    format: &dyn Format,
    file: &FileKey,
    blocks: &[StoredBlock],
    reason: Reason,
) -> Cause {
    planted_faults::fault!(
        "holon-file-sync::a-text-of-holon-that-cannot-be-written-asks-for-the-file-again",
        {
            let named = blocks[1..].iter().find_map(|b| {
                let why = only_line(format, file, &blocks[0], b).err()?;
                Some(Reason(format!(
                    "the line {} cannot be written: {}",
                    b.block.id, why.0
                )))
            });
            Cause::CannotWrite(named.unwrap_or(reason))
        },
        Cause::NoPage(reason)
    )
}

/// The lines of a page that cannot be rendered whole, each one as its file
/// would show it as the only line. A line that cannot be rendered is left out.
pub(super) fn shown_alone(
    format: &dyn Format,
    file: &FileKey,
    blocks: &[StoredBlock],
) -> Vec<StoredBlock> {
    planted_faults::fault!(
        "holon-file-sync::one-bad-line-hides-what-the-file-shows-of-the-others",
        blocks[1..]
            .iter()
            .filter_map(|b| {
                let alone = only_line(format, file, &blocks[0], b).ok()?;
                alone.into_iter().find(|a| a.block.id == b.block.id)
            })
            .collect(),
        Vec::new()
    )
}

/// The next old text of a slot: the text that was taken in, with the lines of
/// the old text that it lacked at their place (`OldMoves`). A lacking line that
/// lives on another page, or that the store cannot place, is not kept: when the
/// slot shows it again, somebody pasted it.
fn slot_old(
    facts: &Facts<'_>,
    file: &FileKey,
    now: &[StoredBlock],
    old: Option<&[StoredBlock]>,
    shown: &Shown,
) -> Arc<str> {
    let has: BTreeSet<&LineId> = now.iter().map(|b| &b.block.id).collect();
    let left_the_page = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-line-that-left-the-page-and-the-slot-is-old-when-it-is-pasted-back",
            match facts.view.lines.get(id) {
                Some(LineNow::Elsewhere { .. }) => true,
                Some(LineNow::NotLoaded | LineNow::NotReachable(_)) => planted_faults::fault!(
                    "holon-file-sync::a-line-that-a-slot-lacks-while-the-store-cannot-place-it-is-an-old-one",
                    true,
                    false
                ),
                _ => false,
            },
            false
        )
    };
    let lacking: Vec<StoredBlock> = old
        .unwrap_or_default()
        .iter()
        .skip(1)
        .filter(|b| !has.contains(&b.block.id) && !left_the_page(&b.block.id))
        .cloned()
        .collect();
    if lacking.is_empty() {
        return shown.text.clone();
    }
    // shortcut: a page that cannot be rendered keeps only the text that was
    // taken in
    render(facts.format, file, &lines::with_kept(now, &lacking))
        .unwrap_or_else(|_| shown.text.clone())
}

/// [`Marks::back`]. It reads no write, so a second try after a stop finds the
/// same lines.
fn back_in_slots(
    job: &Job,
    file: &lines::Side<'_>,
    base: Option<&lines::Side<'_>>,
    before_write: Option<&lines::Side<'_>>,
    facts: &Facts<'_>,
    blocks_of: &dyn Fn(&Arc<str>) -> Vec<StoredBlock>,
) -> BTreeMap<SlotName, BTreeSet<LineId>> {
    let Some(base) = base else {
        return BTreeMap::new();
    };
    let shows = |side: &lines::Side<'_>, b: &StoredBlock| {
        (side.by_id.get(&b.block.id)).map(|s| lines::have_equal_fields(&s.block, &b.block))
    };
    let edited = |b: &&StoredBlock| {
        shows(base, b) != Some(true) && before_write.is_none_or(|old| shows(old, b) != Some(true))
    };
    if let Some(slot) = facts.slot.filter(|_| matches!(job, Job::TakeSlot(_))) {
        let stays =
            |id: &&LineId| (base.by_id.get(*id)).is_some_and(|b| shows(file, b) != Some(false));
        let back = slot.back.iter().filter(stays).cloned().collect();
        return BTreeMap::from([(slot.name.clone(), back)]);
    }
    let mut changed = BTreeMap::new();
    for slot in facts.slots {
        let Some(old) = known_text(&slot.old) else {
            continue;
        };
        let old = blocks_of(&old);
        let brought = (old.iter().filter(edited))
            .filter(|b| shows(file, b) == Some(true))
            .map(|b| b.block.id.clone());
        let brought: BTreeSet<LineId> = brought.collect();
        if !brought.is_subset(&slot.back) {
            changed.insert(slot.name.clone(), &slot.back | &brought);
        }
    }
    changed
}

/// For a planted fault: the two sides of a merge change places.
struct SidesReversed<'a>(&'a dyn Merge);

impl Merge for SidesReversed<'_> {
    fn merge(&self, base: &str, file: &str, store: &str) -> MergeEnd {
        self.0.merge(base, store, file)
    }
}

/// The cut copies that a write put back and that the user changed there: they
/// become lines beside the ones they were copied from.
fn cut_copies_that_stay(between: &moves::Between<'_>, facts: &Facts<'_>) -> Vec<LineNote> {
    (between.marks.iter())
        .filter(|(id, mark)| {
            **mark == LineMark::CutCopy
                && between.text.has(id)
                && moves::cut_copy(&between.base, between.marks, &between.text, id).is_none()
        })
        .filter_map(|(id, _)| match facts.view.lines.get(id) {
            Some(LineNow::Elsewhere { block, .. }) => Some(LineNote::PutBack {
                line: id.clone(),
                seen: TextHash::of(&block.block.content),
            }),
            _ => None,
        })
        .collect()
}

/// The lines that the text of a slot lacks and that Holon moved to another
/// page, without those that went along below one.
fn moved_and_lacking(
    file: &lines::Side<'_>,
    rules: &lines::Rules<'_>,
    facts: &Facts<'_>,
) -> Vec<LineNote> {
    let had = |id: &LineId| {
        rules.deleted_from.is_some_and(|base| base.has(id))
            && rules.before_write.is_none_or(|text| text.has(id))
    };
    if !matches!(
        facts.slot,
        Some(SlotRow {
            old: Base::Known { stamp: Some(_), .. },
            ..
        })
    ) {
        return Vec::new();
    }
    // The page never had such a line, so Holon did not move it.
    let is_copy = |id: &LineId| {
        planted_faults::fault!(
            "holon-file-sync::a-cut-copy-in-a-slot-is-told-as-a-line-that-stays",
            facts.slot.is_some_and(|slot| slot.copies.contains(id)),
            false
        )
    };
    let stays = |id: &LineId| match facts.view.lines.get(id) {
        Some(LineNow::Elsewhere { block, .. }) if !file.has(id) && had(id) && !is_copy(id) => {
            Some(block)
        }
        _ => None,
    };
    let mut notes = Vec::new();
    for id in facts.view.lines.keys() {
        if let Some(block) = stays(id)
            && planted_faults::fault!(
                "holon-file-sync::a-line-that-stays-is-told-beside-the-line-above-it",
                stays(&block.place.parent).is_none(),
                true
            )
        {
            notes.push(LineNote::PutBack {
                line: id.clone(),
                seen: TextHash::of(&block.block.content),
            });
        }
    }
    notes
}

/// The notes of all files after the job: a new note replaces the one of its
/// line, and a note ends when the user touched its line. The note that a
/// deleted page lives stands until the user closes it or the page goes. An old
/// title is nowhere else, so its note stays until the user read it. `of`: the
/// page and the slot of the text.
fn merged_notes(
    before: &[LineNote],
    meaning: &lines::Meaning,
    file: &lines::Side<'_>,
    of: (&PageId, Option<&SlotName>),
) -> Vec<LineNote> {
    let touched = &meaning.touched;
    let line = |n: &LineNote| match n {
        LineNote::PutBack { line, .. } | LineNote::Overruled { line, .. } => Some(line.clone()),
        LineNote::Lacking { .. } | LineNote::OldTitle { .. } | LineNote::MovedTo { .. } => None,
    };
    let renewed: BTreeSet<LineId> = meaning.notes.iter().filter_map(line).collect();
    let kept = planted_faults::fault!(
        "holon-file-sync::only-the-first-note-stays",
        before.len(),
        1
    );
    let mut lacking = planted_faults::fault!(
        "holon-file-sync::a-line-that-goes-is-told-as-one-that-stays",
        &meaning.lacking - touched,
        meaning.lacking.clone()
    );
    let mut notes = Vec::new();
    for note in before.iter().take(kept) {
        match note {
            LineNote::Lacking { page, by, lines } => {
                let lines = lines - touched;
                if (page, by.as_ref()) == of {
                    lacking.extend(lines.into_iter().filter(|id| !file.has(id)));
                    continue;
                }
                if !lines.is_empty() {
                    notes.push(LineNote::Lacking {
                        page: page.clone(),
                        by: by.clone(),
                        lines,
                    });
                }
            }
            _ => {
                let stands = planted_faults::fault!(
                    "holon-file-sync::a-save-ends-the-note-that-a-deleted-page-lives",
                    *note == page_lives(of.0),
                    false
                );
                let touches = |l: &LineId| {
                    planted_faults::fault!(
                        "holon-file-sync::a-take-in-ends-the-notes-of-other-lines",
                        touched.contains(l),
                        true
                    )
                };
                // It tells of values that can be missing; no other note does.
                let lives = planted_faults::fault!(
                    "holon-file-sync::a-later-note-hides-that-a-deleted-line-lives",
                    matches!(note, LineNote::Overruled { what, .. } if *what == Overruled::Life),
                    false
                );
                let replaced = |l: &LineId| renewed.contains(l) && !lives;
                if line(note).is_none_or(|l| (stands || !touches(&l)) && !replaced(&l)) {
                    notes.push(note.clone());
                }
            }
        }
    }
    notes.retain(|note| !meaning.notes.contains(note));
    notes.extend(meaning.notes.iter().cloned());
    if !lacking.is_empty() {
        notes.push(LineNote::Lacking {
            page: of.0.clone(),
            by: of.1.cloned(),
            lines: lacking,
        });
    }
    let stay: BTreeSet<LineId> = (notes.iter())
        .filter_map(|note| match note {
            LineNote::Lacking { lines, .. } => Some(lines.iter().cloned()),
            _ => None,
        })
        .flatten()
        .collect();
    // For a line that the file shows, the note tells of words, not of the line.
    notes.retain(|note| {
        let two_times = match note {
            LineNote::PutBack { line, .. } => stay.contains(line) && !file.has(line),
            _ => false,
        };
        planted_faults::fault!(
            "holon-file-sync::a-line-that-stays-is-told-as-put-back-too",
            !two_times,
            true
        )
    });
    notes
}

/// [`FileRecord::saved`] when the page shows `shown`. A write of Holon sets the
/// stamp of the base too, so only another stamp or text is a save.
pub(crate) fn saved_by_person(record: Option<&FileRecord>, shown: &Shown) -> Option<Stamp> {
    let Some(record) = record else {
        return Some(shown.stamp);
    };
    let writes = record.open_write.as_ref().and_then(new_text);
    let by_holon = writes.is_some_and(|new| new.starts_with(&*shown.text))
        || matches!(
            &record.base,
            Base::Known { text, stamp } if *text == shown.text
                && planted_faults::fault!(
                    "holon-file-sync::a-save-of-the-text-that-holon-knows-is-no-save",
                    stamp.is_none_or(|known| known == shown.stamp),
                    true
                )
        );
    match by_holon {
        true => record.saved,
        false => Some(shown.stamp),
    }
}

/// The lines of [`FileRecord::over`] that a person saved again in the page
/// after the slot. Only when the page shows their word of the base.
pub(super) fn chosen_later(facts: &Facts<'_>, shown: &Shown) -> BTreeSet<LineId> {
    let Some(record) = facts.record else {
        return BTreeSet::new();
    };
    let saved = saved_by_person(Some(record), shown);
    let later = |slot: i128| saved.is_some_and(|page| page.modified_ns > slot);
    (record.over.iter().filter(|(_, slot)| later(**slot)))
        .map(|(line, _)| line.clone())
        .collect()
}

/// A line of [`FileRecord::over`] in the text of the slot that replaced it.
fn as_the_slot_shows_it(
    line: &LineId,
    facts: &Facts<'_>,
    blocks_of: &dyn Fn(&Arc<str>) -> Vec<StoredBlock>,
) -> Option<StoredBlock> {
    let saved = facts.record?.over.get(line)?;
    let text = facts.slots.iter().find_map(|row| match &row.old {
        Base::Known {
            text,
            stamp: Some(stamp),
        } if row.changed.is_some() && stamp.modified_ns == *saved => Some(text),
        _ => None,
    })?;
    (blocks_of(text).into_iter()).find(|block| block.block.id == *line)
}

pub(super) fn page_lives(page: &PageId) -> LineNote {
    LineNote::Overruled {
        line: page.clone(),
        what: Overruled::Life,
    }
}

pub(super) fn saved_at(stamp: &Stamp) -> WallTime {
    let ms = stamp.modified_ns.div_euclid(1_000_000);
    WallTime(i64::try_from(ms).expect("the time of a file fits"))
}

/// Reads only the plan, the end of its act and the version of the view:
/// nothing is decided a second time after the act.
pub(super) fn conclude_take(job: &Job, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    let file = job_file(job, facts);
    let landed = match end {
        ActEnd::Nothing => None,
        ActEnd::Store(Ok(Applied::Done(no))) => Some(no),
        ActEnd::Store(Ok(Applied::Stale(_))) | ActEnd::Store(Err(_)) => return After::default(),
        ActEnd::Store(Ok(Applied::Never(refusal))) => {
            if let Job::TakeSlot(_) = job {
                unreachable!("carry_out sets a refused slot text aside first: {refusal}")
            }
            let cause = Cause::NoPage(Reason(format!("the store refuses this text: {refusal}")));
            return conclude_take(job, refused(cause, job, facts), ActEnd::Nothing, facts);
        }
        end @ (ActEnd::File(_) | ActEnd::Slot(_)) => {
            unreachable!("a take-in changes no file: {end:?}")
        }
    };
    let store = landed.map(|no| {
        let Act::Store(change) = &plan.act else {
            unreachable!("a store change landed")
        };
        (change.doc.clone(), no)
    });
    let store = Vec::from_iter(store);
    let mut changes = Vec::new();
    if plan.notes != facts.notes {
        changes.push(RecordChange::Notes(plan.notes.clone()));
    }
    if let Job::TakeSlot(_) = job {
        let slot = facts.slot.expect("a slot job has its slot");
        if let Some(old) = plan.marks.base {
            let shown = shown(facts.disk).expect("a decided slot text was read");
            let went_back = went_back(slot, facts);
            let version = Some(facts.view.version.clone());
            let (changed, store) = if went_back && plan.copies.iter().any(|c| c.text == shown.text)
            {
                (None, None)
            } else if known_text(&old) != known_text(&slot.old) {
                (Some(saved_at(&shown.stamp)), version)
            } else if went_back
                && planted_faults::fault!(
                    "holon-file-sync::a-blank-text-in-a-slot-ends-the-compare-with-an-older-store",
                    !is_blank(&shown.text),
                    true
                )
            {
                (slot.changed, version)
            } else {
                // Also a text that is put aside, which leaves the old text.
                (slot.changed, slot.store.clone())
            };
            let new_ids = if known_text(&old) == known_text(&slot.old) {
                slot.new_ids.clone()
            } else {
                plan.marks.new_ids
            };
            let back = plan.marks.back.get(&slot.name).unwrap_or(&slot.back);
            changes.push(RecordChange::Slot(SlotRow {
                back: back.clone(),
                pasted: plan.marks.pasted,
                new_ids,
                changed,
                store,
                old: planted_faults::fault!(
                    "holon-file-sync::f72-the-text-of-a-slot-is-compared-with-its-first-old-text-again-after-a-take-in",
                    old,
                    slot.old.clone()
                ),
                decided: planted_faults::fault!(
                    "holon-file-sync::f62-the-mark-says-taken-not-which-text",
                    (shown.stamp, TextHash::of(&shown.text)),
                    slot.decided
                ),
                holds: planted_faults::fault!(
                    "holon-file-sync::a-slot-does-not-know-that-it-holds-the-text-of-another-page",
                    super::write::slot_holds(slot, facts.disk, facts.format),
                    Holds::Own
                ),
                read: Some((shown.stamp, TextHash::of(&shown.text))),
                ..slot.clone()
            }));
        }
        return After {
            changes,
            store,
            seen: Vec::new(),
            over: plan.marks.over,
            ..After::default()
        };
    }
    if plan.marks.ends {
        return ended(facts);
    }
    let Some(base) = plan.marks.base else {
        // The same refusal again: its record tells the net that it was decided
        // for the page of now.
        let again = planted_faults::fault!(
            "holon-file-sync::a-text-that-waits-for-its-last-lines-counts-as-refused-again",
            plan.marks.tail_waits.is_none(),
            true
        ) && !matches!(store_page(facts.view), StorePage::NotNow)
            && shown(facts.disk).is_some_and(|s| {
                plan.marks.refusal.as_ref().and_then(|r| r.saw) == Some(TextHash::of(&s.text))
            });
        if again || plan.marks.refusal != facts.record.and_then(|r| r.refusal.clone()) {
            let parsed = shown(facts.disk)
                // ALLOW(ok): the refusal has the reason; this only looks for the page id
                .and_then(|s| parse_shown(&file, &s.text, facts.record, facts.format).ok());
            let page = planted_faults::fault!(
                "holon-file-sync::a-refused-first-take-in-names-no-page",
                page_for(&file, facts.slot, facts.record, parsed.as_ref()),
                facts
                    .record
                    .map_or_else(|| lines::page_of_file(&file), |r| r.page.clone())
            );
            let record = facts.record.cloned();
            changes.push(RecordChange::Record(Arc::new(FileRecord {
                page: page.clone(),
                refusal: plan.marks.refusal,
                waits: plan.marks.waits,
                ..record.unwrap_or_else(|| new_record(&file, page))
            })));
        }
        return After {
            changes,
            store,
            ..After::default()
        };
    };
    let Base::Known { text, .. } = &base else {
        unreachable!("a take-in has the text that it took in")
    };
    let page = page_for(
        &file,
        facts.slot,
        facts.record,
        // ALLOW(ok): the first part of a page can be no page
        parse_shown(&file, text, facts.record, facts.format)
            .ok()
            .as_ref(),
    );
    let new_page = matches!(&plan.act, Act::Store(c) if c.writes.iter().any(
        |w| matches!(w, BlockWrite::Create { block, .. } if block.block.id == page)
    ));
    let is_sure = |s: &Shown| {
        !s.young
            && matches!(&base, Base::Known { text, stamp: Some(stamp) } if s.text == *text && s.stamp == *stamp)
    };
    let record = FileRecord {
        file: file.clone(),
        page: page.clone(),
        base_young: !shown(facts.disk).is_some_and(is_sure),
        base: planted_faults::fault!(
            "holon-file-sync::a-take-in-that-landed-before-its-page-was-damaged-saves-another-text-as-its-base",
            base,
            match facts.view.pages.first() {
                Some(PageView::Damaged { .. }) if landed.is_some() => facts.record.map_or_else(
                    || Base::NotKnown(Reason("planted".into())),
                    |r| r.base.clone()
                ),
                _ => base,
            }
        ),
        base_file: plan.marks.base_file,
        folder: facts.record.and_then(|r| r.folder.clone()),
        store: Some(facts.view.version.clone()),
        stored: None,
        paired: true,
        format: Some(facts.format.version()),
        saved: shown(facts.disk).and_then(|s| saved_by_person(facts.record, s)),
        over: BTreeMap::new(),
        being_taken_in: None,
        old_title: None,
        open_write: None,
        lines: plan.marks.lines,
        new_ids: plan.marks.new_ids,
        refusal: plan.marks.refusal.filter(|r| match r.cause {
            Cause::PathTaken { .. } => !plan.marks.waits.is_empty(),
            Cause::DiskRefuses(_) => true,
            _ => false,
        }),
        home_unread: false,
        waits: plan.marks.waits,
        owes: plan.marks.owes,
    };
    changes.push(RecordChange::Record(Arc::new(record)));
    let back = planted_faults::fault!(
        "holon-file-sync::a-slot-does-not-know-that-the-page-brought-its-old-text-back",
        plan.marks.back,
        BTreeMap::new()
    );
    changes.extend(facts.slots.iter().filter_map(|slot| {
        let back = back.get(&slot.name)?.clone();
        Some(RecordChange::Slot(SlotRow {
            back,
            ..slot.clone()
        }))
    }));
    if new_page && let Some(no) = landed {
        changes.push(RecordChange::History { page, no });
    }
    After {
        changes,
        store,
        seen: vec![(file, facts.disk.clone())],
        over: BTreeMap::new(),
        ..After::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // All cases, not drawn ones: whose note, what it says, and which lines the
    // user touched.
    #[test]
    fn only_the_note_that_the_page_lives_stands_when_its_line_is_touched() {
        let id = |name: &str| holon_api::EntityUri::block(name);
        let page = id("p1");
        let merged = |before: &[LineNote], new: &[LineNote], touched: &BTreeSet<LineId>| {
            let meaning = lines::Meaning {
                notes: new.to_vec(),
                touched: touched.clone(),
                ..lines::Meaning::default()
            };
            merged_notes(before, &meaning, &lines::Side::new(&[]), (&page, None))
        };
        for line in ["p1", "l"] {
            for what in [Overruled::Life, Overruled::Place, Overruled::OldText] {
                for touched in [vec![], vec!["p1"], vec!["l"], vec!["p1", "l"]] {
                    let line_touched = touched.contains(&line);
                    let touched = touched.into_iter().map(id).collect();
                    let note = LineNote::Overruled {
                        line: id(line),
                        what,
                    };
                    let before = std::slice::from_ref(&note);
                    let stands = !line_touched || line == "p1" && what == Overruled::Life;
                    assert_eq!(
                        merged(before, &[], &touched),
                        Vec::from_iter(stands.then(|| note.clone())),
                        "{note:?}, touched {touched:?}"
                    );
                    assert_eq!(merged(before, before, &touched), before);
                    let later = LineNote::PutBack {
                        line: id(line),
                        seen: TextHash::of("w"),
                    };
                    let both = (stands && what == Overruled::Life).then(|| note.clone());
                    assert_eq!(
                        merged(before, std::slice::from_ref(&later), &touched),
                        Vec::from_iter(both.into_iter().chain([later])),
                        "{note:?} and put back, touched {touched:?}"
                    );
                }
            }
        }
    }

    // All cases, not drawn ones: which note came first, whose lines stay, and
    // whether the text shows the line that was put back.
    #[test]
    fn a_line_that_stays_is_not_told_as_put_back_too() {
        let id = |name: &str| holon_api::EntityUri::block(name);
        let line = StoredBlock {
            block: holon_api::block::Block::new_text(id("l"), id("p1"), "w"),
            place: crate::store_port::Place {
                parent: id("p1"),
                after: None,
            },
        };
        let put_back = LineNote::PutBack {
            line: id("l"),
            seen: TextHash::of("w"),
        };
        for stays in ["l", "other"] {
            for shown in [false, true] {
                for stays_first in [true, false] {
                    let lacking = LineNote::Lacking {
                        page: id("p1"),
                        by: None,
                        lines: BTreeSet::from([id(stays)]),
                    };
                    let mut meaning = lines::Meaning::default();
                    let before = if stays_first {
                        meaning.notes = vec![put_back.clone()];
                        lacking.clone()
                    } else {
                        meaning.lacking = BTreeSet::from([id(stays)]);
                        put_back.clone()
                    };
                    let text = if shown { vec![line.clone()] } else { vec![] };
                    let of = if stays_first { id("p2") } else { id("p1") };
                    let notes =
                        merged_notes(&[before], &meaning, &lines::Side::new(&text), (&of, None));
                    let case = format!("{stays} stays, shown {shown}, first {stays_first}");
                    assert!(notes.contains(&lacking), "{case}: {notes:?}");
                    let one = stays == "l" && !shown;
                    assert_eq!(notes.contains(&put_back), !one, "{case}: {notes:?}");
                }
            }
        }
    }
}
