//! A page of the store goes into its file.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use super::Act;
use super::ActEnd;
use super::After;
use super::Facts;
use super::Plan;
use super::StorePage;
use super::TookOff;
use super::absent_page;
use super::at_first_look;
use super::base_ids;
use super::name::NameCase;
use super::name::moved;
use super::name::name_case;
use super::name::name_refusal;
use super::nothing;
use super::old_blocks;
use super::page_hash;
use super::path_of_page;
use super::render;
use super::shown;
use super::shown_page;
use super::store_page;
use super::take::answer_case;
use super::take::cannot_write;
use super::take::chosen_later;
use super::take::known_text;
use super::take::last_text;
use super::take::new_text;
use super::take::saved_at;
use super::take::saved_by_person;
use crate::file_port::DiskSeen;
use crate::file_port::Failure;
use crate::file_port::FileChange;
use crate::file_port::FileEnd;
use crate::file_port::KeptCopy;
use crate::file_port::SlotName;
use crate::lines;
use crate::notice::Answer;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::OpenWrite;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::store_port::LineNow;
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
    /// The file already shows the store.
    Settle(&'a Shown),
    /// The page and its file are both gone.
    Ended,
    /// As `Ended`, but another file can have the page. When the page comes
    /// back, only the open removal tells that Holon had deleted it.
    OweRemoval,
    Write {
        change: FileChange,
        lines: BTreeSet<LineId>,
        copies: Vec<KeptCopy>,
    },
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
/// renamed one is made only when no other file has the page.
pub(super) fn unless_renamed<'a>(case: WriteCase<'a>, facts: &Facts<'_>) -> WriteCase<'a> {
    let new = matches!(
        case,
        WriteCase::Write {
            change: FileChange::New { .. },
            ..
        }
    );
    let owed = facts.record.is_some_and(|r| r.open_write.is_some());
    let renamed = planted_faults::fault!(
        "holon-file-sync::a-write-makes-a-second-file-beside-a-renamed-one",
        new && owed && facts.took_off != TookOff::Yes && !facts.alone,
        false
    );
    if renamed { WriteCase::Wait } else { case }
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
        None => match path_of_page(facts.format, above, blocks) {
            Ok(file) => file,
            Err(reason) => return WriteCase::Refuse(Cause::NoPath(reason)),
        },
    };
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
            };
        }
    }
    let page = &blocks[0].block.id;
    let store = || shown_page(facts, &file, page);
    let Some(base_blocks) = lines_of_base(facts, &file, page, store, rewrite) else {
        return WriteCase::TakeFirst;
    };
    // A line of the base leaves the file only with a proof.
    let on_page: BTreeSet<&LineId> = blocks.iter().map(|b| &b.block.id).collect();
    let mut kept = Vec::new();
    let mut lacks = facts.view.older_than_known;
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
            LineNow::NotReachable(_) | LineNow::NotLoaded => kept.push(b.clone()),
            LineNow::NotHeld if comes_back || rewrite || lacking_is_deleted => lacks = true,
            LineNow::NotHeld => return WriteCase::TakeFirst,
            LineNow::Elsewhere { .. } => todo!("r2: a line of this file lives on another page"),
            LineNow::Here(_) => panic!(
                "the store view says {} is on the page, and the page does not hold it",
                b.block.id
            ),
        }
    }
    let page_blocks = lines::with_kept(blocks, &kept);
    let refuse =
        |reason| WriteCase::Refuse(cannot_write(facts.format, &file, &page_blocks, reason));
    let text = match render(facts.format, &file, &page_blocks) {
        Ok(text) => text,
        Err(reason) => return refuse(reason),
    };
    let new_blocks = match facts.format.parse(&file, &text) {
        Ok(p) => lines::with_ids(&file, page, &p, &lines::Known::default(), false, None).blocks,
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
    let base_fields: BTreeMap<&LineId, BTreeMap<String, holon_api::Value>> = base_blocks
        .iter()
        .map(|b| (&b.block.id, lines::fields(&b.block)))
        .collect();
    let changed: BTreeSet<LineId> = blocks
        .iter()
        .skip(1)
        .filter(|b| base_fields.get(&b.block.id) != Some(&lines::fields(&b.block)))
        .map(|b| b.block.id.clone())
        .collect();
    let cut = matches!(facts.disk, DiskSeen::CutInLetter(_));
    let copy_of = |text| KeptCopy {
        beside: Some(file.clone()),
        page: page.clone(),
        text,
        lost: Vec::new(),
    };
    // A text without a parse holds no value that can be found again.
    let blocks_of = |text: &str| {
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
            if !cut && *shown.text == *text {
                return WriteCase::Settle(shown);
            }
            let shows_base = shows_base(facts, shown);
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
            if !rewrite && !changed.is_disjoint(&chosen) {
                copies.push(copy_of(shown.text.clone()));
            }
            if rewrite {
                let last = match open {
                    Some(write) => Some(last_text(write).clone()),
                    None => facts.record.and_then(|r| known_text(&r.base)),
                };
                copies.push(copy_of(shown.text.clone()));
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
            // Somebody wrote the text of the last sync again after that sync.
            let synced = facts.record.and_then(|r| match &r.base {
                Base::Known { stamp, .. } => *stamp,
                Base::None | Base::NotKnown(_) => None,
            });
            let written_again = planted_faults::fault!(
                "holon-file-sync::an-older-text-that-is-back-at-a-start-goes-without-a-copy",
                facts.first_look && synced != Some(shown.stamp),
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
        facts.alone,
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
        LineNow::NotHeld => {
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
                    text.map_or(WriteCase::Wait, |text| WriteCase::Write {
                        change: FileChange::New {
                            path: record.file.clone(),
                            text,
                        },
                        lines: open.map_or_else(BTreeSet::new, |w| w.lines.clone()),
                        copies: Vec::new(),
                    })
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
        LineNow::Elsewhere { .. } => todo!("r2: the page of this file is a line of another page"),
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
                    shows_base(facts, shown),
                    true
                ) =>
        {
            shown
        }
        _ => return WriteCase::Wait,
    };
    let Some(base) = lines_of_base(facts, &record.file, &record.page, Vec::new, rewrite) else {
        return WriteCase::TakeFirst;
    };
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
            LineNow::Elsewhere { .. } => todo!("r2: a line of this file lives on another page"),
            LineNow::Here(_) => panic!(
                "the store view says {} is on the page, and the page is absent",
                b.block.id
            ),
        }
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
            at_first_look(facts, copy)
        }),
    }
}

fn synced_file(base: &Base) -> Option<Shown> {
    match base {
        Base::Known {
            text,
            stamp: Some(stamp),
        } => Some(Shown {
            text: text.clone(),
            stamp: *stamp,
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

/// Each case but `Wait` and `TakeFirst` leaves its own mark in the plan, so
/// [`conclude_write`] can see that it decides the same case.
pub(super) fn write_plan(case: &WriteCase<'_>, facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    match case {
        WriteCase::Write { change, copies, .. } => {
            plan.copies = copies.clone();
            plan.marks.ends = matches!(change, FileChange::Remove { .. });
            plan.act = Act::File(change.clone());
        }
        WriteCase::Settle(shown) => {
            plan.marks.base = Some(Base::Known {
                text: shown.text.clone(),
                stamp: Some(shown.stamp),
            });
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
        WriteCase::Wait | WriteCase::TakeFirst => {}
    }
    plan
}

/// The record that is saved before the first step on the disk. The row of
/// [`slot_row`] goes into the same save (`OneSave`).
pub(crate) fn opened(plan: &Plan, facts: &Facts<'_>, slot: SlotName) -> FileRecord {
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
    FileRecord {
        open_write: Some(open),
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
        store: None,
        stored: None,
        paired: true,
        format: None,
        saved: None,
        over: BTreeMap::new(),
        being_taken_in: None,
        old_title: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        waits: Vec::new(),
        owes: BTreeSet::new(),
    }
}

/// The record of the file that a write changes; a new one for a page without
/// a file.
fn record_of_write(file: &FileKey, facts: &Facts<'_>) -> FileRecord {
    if let Some(r) = facts.record {
        return r.clone();
    }
    let page = match store_page(facts.view) {
        StorePage::Here { blocks, .. } => blocks[0].block.id.clone(),
        _ => unreachable!("a write has its page"),
    };
    FileRecord {
        store: planted_faults::fault!(
            "holon-file-sync::a-first-write-that-gets-no-slot-names-a-version-of-the-store",
            None,
            Some(facts.view.version.clone())
        ),
        format: Some(facts.format.version()),
        ..new_record(file, page)
    }
}

/// The end of a write that the disk refused before the open write was saved.
pub(crate) fn not_opened(plan: &Plan, facts: &Facts<'_>, reason: Reason) -> After {
    let Act::File(change) = &plan.act else {
        unreachable!("only a plan with a file change opens a write")
    };
    let record = record_of_write(change.path(), facts);
    After {
        changes: vec![RecordChange::Record(Arc::new(FileRecord {
            refusal: Some(disk_refuses(reason, facts, &record.file)),
            ..record
        }))],
        ..After::default()
    }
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
    ))
}

/// The row of a slot that holds `shown`, which was the file of `record`.
pub(crate) fn row_of_slot(
    name: SlotName,
    record: &FileRecord,
    shown: &Shown,
    came_off: WallTime,
    was_page_for: Duration,
) -> SlotRow {
    let is_base = known_text(&record.base).as_ref() == Some(&shown.text);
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
        store: None,
        was_page_for,
    }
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
        ..write_plan(case, facts)
    };
    assert_eq!(
        again, plan,
        "conclude of a write must have the facts of its decide"
    );
    let record = |r: FileRecord| After {
        changes: vec![RecordChange::Record(Arc::new(r))],
        store: None,
        ..After::default()
    };
    match (case, end) {
        (WriteCase::Wait, _) => After::default(),
        (WriteCase::TakeFirst, _) => {
            let r = facts
                .record
                .expect("only a file with a record is taken in first");
            record(FileRecord {
                being_taken_in: Some(TakenText::NotKnown),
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
        (WriteCase::Settle(_), _) => {
            let r = facts.record.expect("only a file with a record is settled");
            let (refusal, waits) = name_refusal(facts);
            record(FileRecord {
                base: plan.marks.base.expect("a settled plan has its base"),
                base_file: None,
                store: Some(facts.view.version.clone()),
                format: Some(facts.format.version()),
                being_taken_in: None,
                old_title: None,
                new_ids: Vec::new(),
                refusal,
                waits,
                saved: shown(facts.disk).and_then(|s| saved_by_person(Some(r), s)),
                over: BTreeMap::new(),
                ..r.clone()
            })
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
        (WriteCase::Write { .. }, ActEnd::File(end)) => {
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
                _ if absent => r.clone(),
                _ => closed(),
            };
            match end {
                FileEnd::Changed { now, .. } => {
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
                    match done.map(|s| s.stamp) {
                        stamp if stamp.is_some() || unseen => {
                            // The write saw the file at its last base.
                            let (refusal, waits) = name_refusal(facts);
                            let done = FileRecord {
                                base: Base::Known {
                                    text: new.clone(),
                                    stamp,
                                },
                                base_file: None,
                                new_ids: Vec::new(),
                                refusal,
                                waits,
                                over: BTreeMap::new(),
                                ..closed()
                            };
                            record(if absent {
                                // The store gets the page from the file next.
                                FileRecord {
                                    being_taken_in: Some(TakenText::NotKnown),
                                    ..done
                                }
                            } else {
                                FileRecord {
                                    store: Some(facts.view.version.clone()),
                                    format: Some(facts.format.version()),
                                    being_taken_in: None,
                                    old_title: None,
                                    ..done
                                }
                            })
                        }
                        _ => After::default(),
                    }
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

/// The record of the file ends.
pub(super) fn ended(facts: &Facts<'_>) -> After {
    let record = facts.record.expect("only a file with a record ends");
    let notes = matches!(store_page(facts.view), StorePage::Absent)
        .then(|| note_of_page_ends(&record.page, facts))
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

/// The page went again, so the note that it lives says nothing any more.
pub(super) fn note_of_page_ends(page: &PageId, facts: &Facts<'_>) -> Option<RecordChange> {
    let lives = super::take::page_lives(page);
    planted_faults::fault!(
        "holon-file-sync::the-note-that-a-page-lives-stands-after-it-went-again",
        facts.notes.contains(&lives),
        false
    )
    .then(|| {
        let rest = facts.notes.iter().filter(|n| **n != lives);
        RecordChange::Notes(rest.cloned().collect())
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
