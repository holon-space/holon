//! A page that has no file any more, and what the user answers about it.
//!
//! One job does one step, and the net saves its end before the next one: the
//! record ends, then the page goes from the store, then its row ends.

use holon_api::RenderLoss;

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
use super::nothing;
use super::path_of_page;
use super::render;
use super::shown;
use super::shown_page;
use super::store_page;
use super::take::cannot_write;
use super::take::known_text;
use super::write::conclude_write;
use super::write::ended;
use super::write::new_record;
use super::write::note_of_page_ends;
use super::write::write_case;
use super::write::write_plan;
use crate::file_port::DiskSeen;
use crate::file_port::KeptCopy;
use crate::lines;
use crate::notice::Answer;
use crate::notice::By;
use crate::notice::Choice;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::NoFile;
use crate::record::RecordChange;
use crate::record::Refusal;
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
            Some(record) => file_gone(record, &here, facts),
            None => page_goes(&here, facts),
        },
        Job::Answer(Asked::Page(_), answer) => answered(answer, &here, facts),
        _ => unreachable!("{job:?} is about a file"),
    }
}

/// The base of the row counts only while the store has the page.
fn row_ends(facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    plan.marks.end_no_file = true;
    plan
}

/// The store lacks the page of the record too.
fn page_and_file_gone(record: &FileRecord, facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    if !matches!(facts.disk, DiskSeen::Gone(_)) {
        return plan;
    }
    match absent_page(facts) {
        Some(LineNow::Deleted) => plan.marks.ends = true,
        // Without a known version nothing tells a deletion from a store that
        // never had the page.
        Some(LineNow::NotHeld)
            if facts.view.older_than_known
                || planted_faults::fault!(
                    "holon-file-sync::a-page-of-a-record-without-a-store-version-that-both-sides-lack-waits-for-ever",
                    record.store.is_none(),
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
        Some(LineNow::Elsewhere { .. }) => {
            todo!("r2: the file of a page that is a line of another page now is gone")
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
    let there = planted_faults::fault!(
        "holon-file-sync::a-page-goes-though-its-file-is-there-again",
        !matches!(facts.disk, DiskSeen::Gone(_)),
        false
    );
    // No sync had the file, so its absence says nothing about the page.
    if there || matches!(record.base, Base::None) {
        return plan;
    }
    let older = planted_faults::fault!(
        "holon-file-sync::a-page-of-an-older-store-goes-with-its-file",
        facts.view.older_than_known,
        false
    );
    let going = !older && !has_news(record, facts);
    plan.marks.ends = true;
    plan.marks.no_file = Some(if going {
        NoFile {
            page: record.page.clone(),
            why: WhyNoFile::Going {
                at: record.file.clone(),
            },
            base: record.base.clone(),
            store: record.store_without_file(),
            state: None,
        }
    } else {
        gone_with_news(
            &record.page,
            &record.base,
            record.store_without_file(),
            here,
            facts,
        )
    });
    plan
}

/// The record of the file ended before.
fn page_goes(here: &Here<'_>, facts: &Facts<'_>) -> Plan {
    let row = row(facts);
    let WhyNoFile::Going { at } = &row.why else {
        // The user is asked about this page.
        return nothing(facts);
    };
    let there = planted_faults::fault!(
        "holon-file-sync::a-page-goes-though-its-file-came-back-after-a-stop",
        file_is_there(at, &row.page, facts),
        false
    );
    if there {
        return nothing(facts);
    }
    let record = FileRecord {
        base: row.base.clone(),
        ..new_record(at, row.page.clone())
    };
    let news = planted_faults::fault!(
        "holon-file-sync::an-edit-of-holon-after-the-record-ended-goes-with-the-page",
        has_news(&record, facts),
        false
    );
    let mut plan = nothing(facts);
    if news {
        plan.marks.no_file = Some(gone_with_news(
            &row.page,
            &row.base,
            row.store.clone(),
            here,
            facts,
        ));
    } else {
        // Without news the base has all that the page shows.
        let text = known_text(&row.base).expect("a page without a known base has news");
        // A refusal for the layout of a text alone is no news.
        let lost = match facts.format.render(at, here.blocks) {
            Ok(rendered) => rendered.losses,
            Err(reason) => vec![RenderLoss {
                block: row.page.clone(),
                detail: reason.0,
            }],
        };
        let copy = KeptCopy {
            beside: Some(at.clone()),
            page: row.page.clone(),
            text,
            lost,
        };
        plan.copies.extend(at_first_look(facts, copy));
        plan.act = Act::Store(removal(here));
        plan.marks.end_no_file = true;
    }
    plan
}

fn row<'a>(facts: &Facts<'a>) -> &'a NoFile {
    facts
        .no_file
        .expect("a page without a record and without a row never had a file")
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
    let named = facts.format.parse(file, text).ok()?.page?;
    (named != *page).then_some(named)
}

fn gone_with_news(
    page: &PageId,
    base: &Base,
    store: Option<StoreVersion>,
    here: &Here<'_>,
    facts: &Facts<'_>,
) -> NoFile {
    NoFile {
        page: page.clone(),
        why: WhyNoFile::GoneWithNews,
        base: base.clone(),
        store,
        state: Some(state(here, facts)),
    }
}

/// The page as the user is asked about it.
fn state(here: &Here<'_>, facts: &Facts<'_>) -> TextHash {
    let text = path_of_page(facts.format, here.above, here.blocks)
        .and_then(|file| render(facts.format, &file, here.blocks));
    match text {
        Ok(text) => TextHash::of(&text),
        Err(reason) => TextHash::of(&reason.0),
    }
}

/// The store has a line that the last sync did not show like this. A line that
/// it lacks is no news.
fn has_news(record: &FileRecord, facts: &Facts<'_>) -> bool {
    let (file, page) = (&record.file, &record.page);
    let now = shown_page(facts, file, page);
    let base = base_ids(file, page, Some(record), || now.clone(), None, facts.format)
        // A base that is no page shows no line.
        .unwrap_or_default()
        .blocks;
    let values = |b: &StoredBlock| {
        let mut values = lines::fields(&b.block);
        values.retain(|name, _| !facts.format.is_layout(name));
        values
    };
    let base = lines::Side::new(&base);
    planted_faults::fault!(
        "holon-file-sync::a-page-with-a-text-that-no-file-had-goes-with-its-file",
        now.iter().any(|b| {
            base.by_id.get(&b.block.id).is_none_or(|old| {
                values(old) != values(b)
                    || b.block.id != *page && old.place.parent != b.place.parent
            })
        }),
        false
    )
}

/// The page and its lines go; each page below it takes its place.
fn removal(here: &Here<'_>) -> StoreChange {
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
        return row_ends(facts);
    }
    let page = &row.page;
    let path = path_of_page(facts.format, here.above, here.blocks);
    let there = (path.as_ref()).is_ok_and(|file| file_is_there(file, page, facts));
    let now = state(here, facts);
    let same = planted_faults::fault!(
        "holon-file-sync::an-answer-about-a-page-does-not-compare-what-the-user-saw",
        !there && answer.saw.file.is_none() && answer.saw.page == Some(now),
        true
    );
    let mut plan = nothing(facts);
    if !same {
        if row.state != Some(now) {
            plan.marks.no_file = Some(NoFile {
                state: Some(now),
                ..row.clone()
            });
        }
        return plan;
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
            let rendered = match facts.format.render(&file, here.blocks) {
                Ok(rendered) => rendered,
                Err(reason) => {
                    return refuse(cannot_write(facts.format, &file, here.blocks, reason));
                }
            };
            let record = FileRecord {
                base: row.base.clone(),
                ..new_record(&file, page.clone())
            };
            let news = planted_faults::fault!(
                "holon-file-sync::a-text-that-no-file-had-goes-without-a-copy",
                has_news(&record, facts),
                false
            );
            if news {
                plan.copies.push(KeptCopy {
                    beside: None,
                    page: page.clone(),
                    text: rendered.text.into(),
                    lost: rendered.losses,
                });
            }
            plan.act = Act::Store(removal(here));
            plan.marks.end_no_file = true;
            plan
        }
        Choice::DiscardFileEdit | Choice::KeepFileCopy | Choice::PublishHere => {
            unreachable!(
                "{:?} is no answer about a page without a file",
                answer.choice
            )
        }
    }
}

pub(super) fn conclude_home(plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    if let Act::File(_) = plan.act {
        return conclude_write(&write_case(facts), plan, end, facts);
    }
    let store = match (&plan.act, end) {
        (Act::Nothing, ActEnd::Nothing) => None,
        (Act::Store(change), ActEnd::Store(Ok(Applied::Done(no)))) => {
            Some((change.doc.clone(), no))
        }
        // The next try reads what the store has now.
        (Act::Store(_), ActEnd::Store(Ok(Applied::Stale(_)) | Err(_))) => return After::default(),
        (act, end) => unreachable!("{act:?} ended as {end:?}"),
    };
    let mut changes = Vec::new();
    if plan.marks.ends {
        changes.extend(ended(facts).changes);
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
        if matches!(plan.act, Act::Store(_)) {
            changes.extend(note_of_page_ends(page, facts));
        }
    }
    After {
        changes,
        store,
        ..After::default()
    }
}
