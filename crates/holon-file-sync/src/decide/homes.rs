//! A page that has no file any more, and what the user answers about it.
//!
//! One job does one step, and the net saves its end before the next one: the
//! record ends, then the page goes from the store, then its row ends.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use holon_api::LossKind;
use holon_api::RenderLoss;
use holon_api::Value;

use super::Act;
use super::ActEnd;
use super::After;
use super::Asked;
use super::Facts;
use super::Job;
use super::Plan;
use super::StorePage;
use super::absent_page;
use super::at_first_look;
use super::base_ids;
use super::name::same_name;
use super::name::set_title;
use super::name::stem;
use super::nothing;
use super::path_of_page;
use super::render;
use super::shown;
use super::store_page;
use super::take::cannot_write;
use super::take::known_text;
use super::take::saved_at;
use super::words;
use super::write::conclude_write;
use super::write::ended;
use super::write::new_record;
use super::write::notes_of_page_end;
use super::write::write_case;
use super::write::write_plan;
use crate::file_port::DiskSeen;
use crate::file_port::KeptCopy;
use crate::lines;
use crate::net::whereis::Proof;
use crate::net::whereis::WhereIs;
use crate::notice::Answer;
use crate::notice::By;
use crate::notice::Choice;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Holds;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NoFile;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::SlotRow;
use crate::record::WhyNoFile;
use crate::store_port::Applied;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::Place;
use crate::store_port::StoreChange;
use crate::store_port::StoreDoc;
use crate::store_port::StoreVersion;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::TextHash;

/// The page as the store has it.
struct Here<'a> {
    doc: &'a StoreDoc,
    above: &'a [holon_api::block::Block],
    blocks: &'a [StoredBlock],
    below: &'a [PageBelow],
}

pub(super) fn home_plan(job: &Job, facts: &Facts<'_>) -> Plan {
    let here = match store_page(facts.view) {
        StorePage::Here {
            doc,
            above,
            blocks,
            below,
        } => Here {
            doc,
            above,
            blocks,
            below,
        },
        StorePage::NotNow => return nothing(facts),
        StorePage::Absent => {
            return match facts.record {
                Some(record) => page_and_file_gone(record, facts),
                None => row_ends(facts),
            };
        }
    };
    match job {
        Job::PageLost(_) => match facts.record {
            Some(record) => planted_faults::fault!(
                "holon-file-sync::the-page-goes-before-its-record-ends",
                file_gone(record, &here, facts),
                page_goes_first(record, &here, facts)
            ),
            None => page_goes(&here, facts),
        },
        Job::Answer(Asked::Page(_), answer) => answered(answer, &here, facts),
        _ => unreachable!("{job:?} is about a file"),
    }
}

/// The base of the row counts only while the store has the page.
fn row_ends(facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    plan.marks.end_no_file = !stays_known(facts);
    plan
}

/// Only the record or the row knows that Holon deleted the page, and a file of
/// it can still come.
pub(super) fn stays_known(facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-deletion-of-holon-is-forgotten-beside-a-file-that-nobody-can-read",
        facts.where_is.is_some_and(|at| !at.is_nowhere()),
        false
    )
}

/// The store lacks the page of the record too.
fn page_and_file_gone(record: &FileRecord, facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    if !matches!(facts.disk, DiskSeen::Gone(_)) {
        return plan;
    }
    match absent_page(facts) {
        Some(LineNow::Deleted) => plan.marks.ends = !stays_known(facts),
        // Without a known version nothing tells a deletion from a store that
        // never had the page.
        Some(LineNow::NotHeld | LineNow::Elsewhere { .. })
            if planted_faults::fault!(
                "holon-file-sync::a-page-that-is-a-line-in-an-older-store-is-lost-without-a-copy",
                facts.view.older_than_known,
                facts.view.older_than_known && matches!(absent_page(facts), Some(LineNow::NotHeld))
            ) || planted_faults::fault!(
                "holon-file-sync::a-page-of-a-record-without-a-store-version-that-both-sides-lack-waits-for-ever",
                record.store.is_none() && matches!(absent_page(facts), Some(LineNow::NotHeld)),
                false
            ) =>
        {
            plan.marks.ends = planted_faults::fault!(
                "holon-file-sync::a-page-that-neither-an-older-store-nor-a-file-has-waits-for-ever",
                true,
                false
            );
            // A base that nobody can read leaves no text to keep.
            let copy = known_text(&record.base).map(|text| KeptCopy {
                why: None,
                beside: Some(record.file.clone()),
                page: record.page.clone(),
                text,
                lost: Vec::new(),
            });
            plan.copies = planted_faults::fault!(
                "holon-file-sync::a-page-that-an-older-store-lacks-goes-without-a-copy",
                Vec::from_iter(copy),
                Vec::new()
            );
        }
        // The line and those below it stay on their page.
        Some(LineNow::Elsewhere { .. }) => {
            plan.marks.ends = planted_faults::fault!(
                "holon-file-sync::the-record-of-a-gone-file-whose-page-is-a-line-stays",
                !stays_known(facts),
                false
            );
        }
        Some(LineNow::NotHeld | LineNow::NotLoaded | LineNow::NotReachable(_)) | None => {}
        Some(LineNow::Here(_)) => unreachable!("absent_page refuses it"),
    }
    plan
}

/// The record ends in each case; its base goes into the row of the page.
fn file_gone(record: &FileRecord, here: &Here<'_>, facts: &Facts<'_>) -> Plan {
    assert!(
        record.open_write.is_none(),
        "an open write explains why the file {} is gone",
        record.file.as_str()
    );
    let mut plan = nothing(facts);
    let together = planted_faults::fault!(
        "holon-file-sync::the-pages-go-when-all-files-went-together",
        facts.where_is == Some(&WhereIs::AllWent),
        false
    );
    if together {
        waits_end(&mut plan, record, here);
        return plan;
    }
    // No sync had the file, so its absence says nothing about the page.
    let went = matches!(facts.where_is, Some(WhereIs::Gone(_) | WhereIs::LineIn(_)));
    if !went || matches!(record.base, Base::None) {
        return plan;
    }
    if let Some(slot) = taken_off_by_holon(&record.page, &record.base, facts) {
        plan.marks.ends = true;
        if !stays_where_it_was_put(&mut plan, slot, record, here, facts) {
            plan.notes.extend(name_goes(slot, here, facts));
        }
        return plan;
    }
    let older = planted_faults::fault!(
        "holon-file-sync::a-page-of-an-older-store-goes-with-its-file",
        facts.view.older_than_known,
        false
    );
    let going = !older && words::all_in_the_file(record, facts).is_some();
    plan.marks.ends = true;
    plan.marks.no_file = Some(if going {
        NoFile {
            page: record.page.clone(),
            why: WhyNoFile::Going {
                at: record.file.clone(),
            },
            base: record.base.clone(),
            base_file: record.base_file.as_ref().unwrap_or(&record.file).clone(),
            lines: record.lines.clone(),
            store: record.store_without_file(),
            state: None,
        }
    } else {
        gone_with_news(record, record.store_without_file(), here, facts)
    });
    plan
}

/// No file is left that a line of the page can have moved to: it stays, and one
/// note tells it.
fn waits_end(plan: &mut Plan, record: &FileRecord, here: &Here<'_>) {
    let on_page = |id: &LineId| here.blocks.iter().any(|b| b.block.id == *id);
    let waits = |id: &LineId, mark: &LineMark| {
        matches!(
            mark,
            LineMark::Waits {
                was: Some(_),
                left: None,
                ..
            }
        ) && planted_faults::fault!(
            "holon-file-sync::a-line-that-went-to-another-page-is-told-as-one-that-stays",
            on_page(id),
            true
        )
    };
    let mut stay: BTreeSet<LineId> = (record.lines.iter())
        .filter(|(id, mark)| waits(id, mark))
        .map(|(id, _)| id.clone())
        .collect();
    if planted_faults::fault!(
        "holon-file-sync::a-line-whose-wait-ends-without-a-file-stays-in-silence",
        stay.is_empty(),
        true
    ) {
        return;
    }
    planted_faults::fault!(
        "holon-file-sync::a-line-that-stays-waits-for-ever",
        plan.marks.lines.retain(|id, _| !stay.contains(id)),
        ()
    );
    let still_waits = |mark: &LineMark| matches!(mark, LineMark::Waits { .. });
    if plan.marks.refusal.is_none() && !plan.marks.lines.values().any(still_waits) {
        plan.marks.waits.clear();
    }
    plan.notes.retain(|note| match note {
        LineNote::Lacking {
            page,
            by: None,
            lines,
        } if *page == record.page => {
            stay.extend(lines.iter().cloned());
            false
        }
        _ => true,
    });
    plan.notes.push(LineNote::Lacking {
        page: record.page.clone(),
        by: None,
        lines: stay,
    });
}

/// The record of the file ended before.
fn page_goes(here: &Here<'_>, facts: &Facts<'_>) -> Plan {
    let row = row(facts);
    let gets_a_file = |slot| {
        let mut plan = nothing(facts);
        plan.marks.end_no_file = true;
        plan.notes.extend(name_goes(slot, here, facts));
        plan
    };
    let at = match &row.why {
        WhyNoFile::Going { at } => at,
        // The file of another page is at its path now (EXCHANGEINWRITE1987).
        WhyNoFile::Replaced { .. } => {
            let mut plan = planted_faults::fault!(
                "holon-file-sync::a-replaced-page-whose-file-holon-took-off-stays-without-a-file",
                taken_off_by_holon(&row.page, &row.base, facts),
                None
            )
            .map_or_else(|| nothing(facts), gets_a_file);
            // FILEAGAINWHENFREE1987. The job reads the path only when no other
            // file can have the page.
            plan.marks.end_no_file |= planted_faults::fault!(
                "holon-file-sync::a-replaced-page-stays-without-a-file-though-its-path-is-free",
                matches!(facts.disk, DiskSeen::Gone(_)),
                false
            );
            return plan;
        }
        WhyNoFile::GoneWithNews => return asked_about_now(row, here, facts),
    };
    if let Some(slot) = taken_off_by_holon(&row.page, &row.base, facts) {
        return gets_a_file(slot);
    }
    // `where_is` is from the start of this job, and the file can come back
    // since.
    if planted_faults::fault!(
        "holon-file-sync::a-page-goes-though-its-job-read-its-file",
        file_is_there(at, &row.page, facts),
        false
    ) {
        return nothing(facts);
    }
    let Some(WhereIs::Gone(proof)) = facts.where_is else {
        return nothing(facts);
    };
    let record = record_of_going(row, at);
    let mut plan = nothing(facts);
    let Some(no_news) = words::all_in_the_file(&record, facts) else {
        plan.marks.no_file = Some(gone_with_news(&record, row.store.clone(), here, facts));
        return plan;
    };
    let in_unread_slot = planted_faults::fault!(
        "holon-file-sync::a-page-goes-without-a-copy-beside-a-slot-that-nobody-can-read",
        facts.in_unread_slot,
        false
    );
    // Without news the base has all that the page shows.
    let text = known_text(&row.base).expect("a page without a known base has news");
    // A refusal for the layout of a text alone is no news.
    let lost = match facts.format.render(at, here.blocks) {
        Ok(rendered) => rendered.losses,
        Err(reason) => planted_faults::fault!(
            "holon-file-sync::a-page-that-the-format-refuses-goes-without-a-word-about-it",
            vec![RenderLoss {
                block: row.page.clone(),
                field: "content".into(),
                value: here.blocks[0].block.content.clone(),
                kind: LossKind::Refused(reason.0),
            }],
            Vec::new()
        ),
    };
    let copy = KeptCopy {
        why: None,
        beside: Some(at.clone()),
        page: row.page.clone(),
        text,
        lost,
    };
    let always = in_unread_slot || facts.may_be_in.is_some() || at_first_look(facts);
    let words = no_news.or_in_a_copy(&record, facts, copy, always);
    goes(&mut plan, here, words, LetsGo::Gone(proof.clone()));
    plan.marks.end_no_file = true;
    plan
}

/// The store keeps the page, so its row ends and a write makes the file.
pub(crate) fn gets_its_file_again(facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    plan.marks.end_no_file = true;
    plan
}

/// What the record of the file `at` knew of the page as it ended.
pub(crate) fn record_of_going(row: &NoFile, at: &FileKey) -> FileRecord {
    FileRecord {
        base: row.base.clone(),
        base_young: true,
        lines: row.lines.clone(),
        store: row.store.clone(),
        being_taken_in: row.doubt(),
        ..new_record(at, row.page.clone())
    }
}

/// For a page whose record ended, and that still has to leave the store.
pub(super) fn ended_record(job: &Job, facts: &Facts<'_>) -> Option<FileRecord> {
    let (Job::PageLost(_), None, Some(row)) = (job, facts.record, facts.no_file) else {
        return None;
    };
    let WhyNoFile::Going { at } = &row.why else {
        return None;
    };
    Some(record_of_going(row, at))
}

/// The lines of the last sync that the page `store` lacks as it goes.
pub(super) fn moved_off(store: &[StoredBlock], job: &Job, facts: &Facts<'_>) -> Vec<StoredBlock> {
    let Some(record) = ended_record(job, facts) else {
        return Vec::new();
    };
    let base = base_ids(
        &record.file,
        &record.page,
        Some(&record),
        Vec::new,
        None,
        facts.format,
    );
    // A base that is no page shows no line.
    let mut lines = base.unwrap_or_default().blocks;
    lines.retain(|old| store.iter().all(|b| b.block.id != old.block.id));
    planted_faults::fault!(
        "holon-file-sync::a-page-that-goes-forgets-the-lines-that-holon-moved-off",
        lines
            .iter()
            .map(|old| *crate::moves::in_mark(old))
            .collect(),
        Vec::new()
    )
}

fn row<'a>(facts: &Facts<'a>) -> &'a NoFile {
    facts
        .no_file
        .expect("a page without a record and without a row never had a file")
}

/// A person gave the file of the page the name of another file, and a write of
/// Holon took it off there (OPENOVER1987): the page gets a file again.
fn taken_off_by_holon<'a>(page: &PageId, base: &Base, facts: &Facts<'a>) -> Option<&'a SlotRow> {
    let slots = facts.holder_slots.iter();
    planted_faults::fault!(
        "holon-file-sync::a-page-goes-when-holon-took-its-file-off-another-path",
        (slots.filter(|slot| holon_took_off(slot, page, base))).max_by_key(|slot| slot.came_off.0),
        None
    )
}

/// The slot has the file of the page, which stood at the path of another one.
pub(crate) fn holon_took_off(slot: &SlotRow, page: &PageId, base: &Base) -> bool {
    let (synced, stamp) = match base {
        Base::Known { text, stamp } => (Some(TextHash::of(text)), stamp.as_ref()),
        Base::None | Base::NotKnown(_) => (None, None),
    };
    let (seen, text) = slot.read.as_ref().unwrap_or(&slot.decided);
    // A copy with the text of the last sync goes with its page.
    let copy = synced == Some(*text) && stamp.is_some_and(|s| s.inode != seen.inode);
    // The page can have a new file since.
    let before = stamp.is_some_and(|s| slot.came_off < saved_at(s));
    slot.holds == Holds::Other(page.clone()) && !copy && !before
}

/// The path that decides where a page gets its next file, until it was read.
pub(super) fn path_to_read(facts: &Facts<'_>) -> Option<FileKey> {
    let record = facts.record?;
    let slot = taken_off_by_holon(&record.page, &record.base, facts)?;
    let known = slot.file == record.file || facts.others.contains_key(&slot.file);
    (!known).then(|| slot.file.clone())
}

/// The page gets its next file at the path of its title, so the name that a
/// person gave its file at the path of the slot goes.
fn name_goes(slot: &SlotRow, here: &Here<'_>, facts: &Facts<'_>) -> Option<LineNote> {
    let page = &here.blocks[0].block;
    let note = LineNote::OldTitle {
        page: page.id.clone(),
        title: stem(&slot.file).into(),
    };
    planted_faults::fault!(
        "holon-file-sync::a-name-that-cannot-stay-goes-without-a-note",
        !same_name(facts.format, &page.title(), stem(&slot.file)) && !facts.notes.contains(&note),
        false
    )
    .then_some(note)
}

/// The person moved the file to the path of the slot. A page of that path that
/// is there keeps it, and a new title from Holon goes before the new name.
/// `false`: the page gets the path of its title.
fn stays_where_it_was_put(
    plan: &mut Plan,
    slot: &SlotRow,
    record: &FileRecord,
    here: &Here<'_>,
    facts: &Facts<'_>,
) -> bool {
    let free = planted_faults::fault!(
        "holon-file-sync::a-page-gets-a-path-where-another-file-stands",
        (facts.others.get(&slot.file)).is_some_and(|o| matches!(o.now, DiskSeen::Gone(_))),
        true
    );
    let old_path = record.base_file.as_ref().unwrap_or(&record.file);
    let title_at = |file: &FileKey| {
        // ALLOW(ok): without the old title nothing proves that only the path
        // changed
        let parsed = facts.format.parse(file, &known_text(&record.base)?).ok()?;
        Some(parsed.blocks[0].block.title())
    };
    let (Some(old), Some(new)) = (title_at(old_path), title_at(&slot.file)) else {
        return false;
    };
    let mut page = here.blocks[..1].to_vec();
    if !free || !same_name(facts.format, &page[0].block.title(), &old) {
        return false;
    }
    plan.marks.next_file = planted_faults::fault!(
        "holon-file-sync::a-page-that-came-off-another-path-gets-a-file-at-its-old-path",
        Some(slot.file.clone()),
        None
    );
    // Else the title stands in the text, or belongs to all who share the page.
    if old != new && *here.doc == StoreDoc::Global {
        set_title(&mut page, &new);
        plan.act = Act::Store(StoreChange {
            doc: here.doc.clone(),
            expects: vec![(
                here.doc.clone(),
                Expect::Subtree {
                    blocks: here.blocks.to_vec(),
                    pages: here.below.to_vec(),
                },
            )],
            writes: vec![BlockWrite::SetField {
                block: page[0].block.id.clone(),
                field: lines::field_of("content"),
                value: Some(Value::String(page[0].block.content.clone())),
            }],
        });
    } else {
        plan.marks.name_goes = name_goes(slot, here, facts);
    }
    true
}

/// Only a listing proves that a file is gone. The text of another page at the
/// path is not the file of this one.
fn file_is_there(file: &FileKey, page: &PageId, facts: &Facts<'_>) -> bool {
    match shown(facts.disk) {
        Some(_) => other_page(file, page, facts).is_none(),
        None => !matches!(facts.disk, DiskSeen::Gone(_)),
    }
}

/// The page that the text at the path names, when it is another one.
fn other_page(file: &FileKey, page: &PageId, facts: &Facts<'_>) -> Option<PageId> {
    let text = &shown(facts.disk)?.text;
    // ALLOW(ok): a text that does not parse names no other page
    let named = facts.format.parse(file, text).ok()?.page?;
    (named != *page).then_some(named)
}

fn gone_with_news(
    record: &FileRecord,
    store: Option<StoreVersion>,
    here: &Here<'_>,
    facts: &Facts<'_>,
) -> NoFile {
    NoFile {
        page: record.page.clone(),
        why: WhyNoFile::GoneWithNews,
        base_file: record.base_file.as_ref().unwrap_or(&record.file).clone(),
        base: record.base.clone(),
        lines: planted_faults::fault!(
            "holon-file-sync::the-marks-of-a-record-end-with-it",
            record.lines.clone(),
            BTreeMap::new()
        ),
        store,
        state: Some(state(here, facts)),
    }
}

/// The page as the user is asked about it.
fn state(here: &Here<'_>, facts: &Facts<'_>) -> TextHash {
    let text = path_of_page(facts.format, facts.folder, here.above, here.blocks)
        .and_then(|file| render(facts.format, &file, here.blocks));
    match text {
        Ok(text) => TextHash::of(&text),
        Err(reason) => TextHash::of(&reason.0),
    }
}

/// Why a page may go: nothing else lets the store delete one.
enum LetsGo {
    Gone(#[expect(dead_code, reason = "only `where_is` makes one")] Proof),
    UserSaysSo,
}

/// The page goes, and what only the store has of it goes into its copy.
fn goes(plan: &mut Plan, here: &Here<'_>, words: words::Safe, why: LetsGo) {
    plan.copies.extend(words.copy());
    plan.act = Act::Store(removal(here, why));
}

/// The page and its lines go; each page below it takes its place.
fn removal(here: &Here<'_>, _: LetsGo) -> StoreChange {
    let page = &here.blocks[0];
    let mut after = page.block.id.clone();
    let mut writes = Vec::new();
    let below = planted_faults::fault!(
        "holon-file-sync::the-pages-below-a-page-go-with-it",
        here.below,
        &[]
    );
    for b in below {
        writes.push(BlockWrite::Move {
            block: b.page.clone(),
            place: Place {
                parent: page.place.parent.clone(),
                after: Some(std::mem::replace(&mut after, b.page.clone())),
            },
        });
    }
    writes.push(BlockWrite::Delete(page.block.id.clone()));
    StoreChange {
        doc: here.doc.clone(),
        expects: vec![(
            here.doc.clone(),
            Expect::Subtree {
                blocks: here.blocks.to_vec(),
                pages: here.below.to_vec(),
            },
        )],
        writes,
    }
}

/// An answer counts only for the page that its question showed, so the question
/// is about the page of now.
fn asked_about_now(row: &NoFile, here: &Here<'_>, facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    let now = Some(state(here, facts));
    let differs = planted_faults::fault!(
        "holon-file-sync::a-question-about-a-page-stays-as-it-was-when-the-page-changes",
        row.state != now,
        false
    );
    if differs {
        plan.marks.no_file = Some(NoFile {
            state: now,
            ..row.clone()
        });
    }
    plan
}

fn answered(answer: &Answer, here: &Here<'_>, facts: &Facts<'_>) -> Plan {
    let row = row(facts);
    // A try before this one saved the record of the new file, so the question
    // ends. The open write ends as each other one: a text that is there is
    // taken in first.
    let has_file = planted_faults::fault!(
        "holon-file-sync::an-answer-writes-again-beside-the-record-of-the-new-file",
        facts.record.is_some(),
        false
    );
    if has_file {
        let mut plan = nothing(facts);
        plan.marks.end_no_file = true;
        return plan;
    }
    let page = &row.page;
    let path = path_of_page(facts.format, facts.folder, here.above, here.blocks);
    let there = (path.as_ref()).is_ok_and(|file| file_is_there(file, page, facts));
    let now = state(here, facts);
    let same = planted_faults::fault!(
        "holon-file-sync::an-answer-about-a-page-does-not-compare-what-the-user-saw",
        !there && answer.saw.file.is_none() && answer.saw.page == Some(now),
        true
    );
    let mut plan = nothing(facts);
    if !same {
        return asked_about_now(row, here, facts);
    }
    let refuse = |cause| {
        let mut plan = nothing(facts);
        plan.marks.refusal = Some(Refusal {
            cause,
            saw: None,
            names: Default::default(),
            page: Some(now),
        });
        plan
    };
    match answer.choice {
        Choice::RewriteFromStore => {
            // ALLOW(ok): `write_case` refuses the page with the reason
            let other = (path.as_ref().ok()).and_then(|file| other_page(file, page, facts));
            match other {
                Some(by) => refuse(Cause::PathTaken { by }),
                None => write_plan(&write_case(facts), facts),
            }
        }
        Choice::AcceptRemoval => {
            let agent = planted_faults::fault!(
                "holon-file-sync::an-agent-deletes-a-page",
                matches!(answer.by, By::Agent(_)),
                false
            );
            if agent {
                return plan;
            }
            let file = match path {
                Ok(file) => file,
                Err(reason) => return refuse(Cause::NoPath(reason)),
            };
            let rendered = match words::whole_page(facts.format, &file, here.blocks) {
                Ok(rendered) => rendered,
                Err(reason) => {
                    return refuse(cannot_write(facts.format, &file, here.blocks, reason));
                }
            };
            let record = FileRecord {
                base: row.base.clone(),
                ..new_record(&file, page.clone())
            };
            let copy = KeptCopy {
                why: None,
                beside: None,
                page: page.clone(),
                text: rendered.text.into(),
                lost: rendered.losses,
            };
            let words = words::or_in_a_copy(&record, facts, copy);
            goes(&mut plan, here, words, LetsGo::UserSaysSo);
            plan.marks.end_no_file = !stays_known(facts);
            plan
        }
    }
}

pub(super) fn conclude_home(plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    if let Act::File(_) = plan.act {
        return conclude_write(&write_case(facts), plan, end, facts);
    }
    let store = match (&plan.act, end) {
        (Act::Nothing, ActEnd::Nothing) => Vec::new(),
        (Act::Store(change), ActEnd::Store(Ok(Applied::Done(no)))) => {
            vec![(change.doc.clone(), no)]
        }
        // The next try reads what the store has now.
        (Act::Store(_), ActEnd::Store(Ok(Applied::Stale(_)) | Err(_))) => return After::default(),
        (act, end) => unreachable!("{act:?} ended as {end:?}"),
    };
    let mut changes = Vec::new();
    if plan.notes != facts.notes {
        changes.push(RecordChange::Notes(plan.notes));
    }
    if plan.marks.ends {
        changes.extend(ended(facts).changes);
    }
    if let Some(record) = facts.record
        && !plan.marks.ends
        && plan.marks.lines != record.lines
    {
        changes.push(RecordChange::Record(Arc::new(FileRecord {
            lines: plan.marks.lines.clone(),
            waits: plan.marks.waits.clone(),
            ..record.clone()
        })));
    }
    if let Some(file) = &plan.marks.next_file {
        let page = facts.record.expect("its record ends").page.clone();
        changes.push(RecordChange::Record(Arc::new(new_record(file, page))));
    }
    if let Some(no_file) = plan.marks.no_file {
        let saved = planted_faults::fault!(
            "holon-file-sync::a-page-without-a-file-leaves-no-row-when-its-record-ends",
            true,
            false
        );
        changes.extend(saved.then_some(RecordChange::NoFile(no_file)));
    }
    if plan.marks.end_no_file {
        let page = &row(facts).page;
        changes.push(RecordChange::EndNoFile(page.clone()));
        if matches!(plan.act, Act::Store(_)) || matches!(store_page(facts.view), StorePage::Absent)
        {
            changes.extend(notes_of_page_end(page, facts));
        }
    }
    After {
        changes,
        name_goes: plan.marks.name_goes,
        store,
        ..After::default()
    }
}

/// For the planted fault in [`page_change`]: the record stays.
fn page_goes_first(record: &FileRecord, here: &Here<'_>, facts: &Facts<'_>) -> Plan {
    let plan = file_gone(record, here, facts);
    match &plan.marks.no_file {
        Some(row) if matches!(row.why, WhyNoFile::Going { .. }) => page_goes(
            here,
            &Facts {
                no_file: Some(row),
                ..*facts
            },
        ),
        _ => plan,
    }
}
