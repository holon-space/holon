//! The values of a deleted line that its file did not show, and the text of one
//! that Holon wrote over an older text.

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::LossKind;
use holon_api::RenderLoss;
use holon_api::Value;
use holon_api::block::Block;

use super::Act;
use super::Asked;
use super::Facts;
use super::Job;
use super::Plan;
use super::StorePage;
use super::moved;
use super::path_of_page;
use super::second;
use super::store_page;
use super::take::known_text;
use super::take::only_line;
use super::take::shown_alone;
use super::take::shown_blocks;
use crate::file_port::KeptCopy;
use crate::format::Format;
use crate::lines;
use crate::moves;
use crate::record::FileRecord;
use crate::record::Hidden;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::Overruled;
use crate::record::WhyNoFile;
use crate::store_port::BlockWrite;
use crate::store_port::LineNow;
use crate::store_port::PageView;
use crate::store_port::Place;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::store_port::WantedLine;
use crate::store_port::Wants;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;

type Fields = BTreeMap<String, Value>;

/// Gives each line that `plan` makes its values back, and says which rows its
/// deletions need and which rows are of lines that live again.
pub(super) fn add(plan: &mut Plan, job: &Job, facts: &Facts<'_>) {
    let store: &[StoredBlock] = match store_page(facts.view) {
        StorePage::Here { blocks, .. } => blocks,
        StorePage::Absent | StorePage::NotNow => &[],
    };
    plan.marks.gone_in_holon = gone_in_holon(job, facts);
    let mut made = BTreeSet::new();
    if let Act::Store(change) = &mut plan.act {
        let gone = deleted(&change.writes, store);
        if !gone.is_empty() {
            plan.marks.hidden = rows(&gone, store, job, facts);
        }
        plan.marks.deleted = gone;
        let back = give_back(
            &mut change.writes,
            store,
            &plan.marks.gone_in_holon,
            job,
            facts,
        );
        made = back.made;
        let stand: Vec<_> = (back.stand.into_iter())
            .filter(|id| !told(id, &plan.notes))
            .map(|line| LineNote::Overruled {
                line,
                what: Overruled::OldText,
            })
            .collect();
        plan.notes.extend(stand);
        for copy in back.copies {
            if !plan.copies.contains(&copy) {
                plan.copies.push(copy);
            }
        }
        // A page that is made again is a new file for the user.
        let page_lives = planted_faults::fault!(
            "holon-file-sync::a-page-that-is-made-again-tells-of-each-line",
            !store.is_empty(),
            true
        );
        if page_lives {
            let notes = notes_of(&made, &plan.notes, facts);
            plan.notes.extend(notes);
        } else if let Some(page) = change.writes.iter().find_map(created) {
            let page = &page.block.id;
            // When the page went with its file, only its own row is not about a
            // deletion in Holon.
            let with_file = of_deleted(page, facts).is_some();
            let record = facts.record.filter(|r| r.page == *page);
            let last = record.and_then(|r| known_text(&r.base));
            let last = last.map(|text| facts.format.ids_in(&text));
            // The lines of the last sync went with the page, and its own note
            // tells of them.
            let went_before = |id: &LineId| {
                planted_faults::fault!(
                    "holon-file-sync::a-line-of-another-page-comes-back-with-a-deleted-page-without-a-note",
                    planted_faults::fault!(
                        "holon-file-sync::a-line-that-went-with-its-page-comes-back-with-a-note-of-its-own",
                        last.as_ref().is_some_and(|ids| !ids.contains(id)),
                        record.is_some()
                    ),
                    false
                )
            };
            let mut lines = made.clone();
            lines.retain(|id| id != page && (with_file || went_before(id)));
            let notes = notes_of(&lines, &plan.notes, facts);
            plan.notes.extend(notes);
        }
        // Also in a new file: the text of another page had the line.
        let made = (change.writes.iter().filter_map(created)).map(|b| &b.block.id);
        let proven = made.filter(|id| facts.proven.get(*id) == Some(&true));
        let notes: Vec<_> = proven
            .filter(|id| !told(id, &plan.notes))
            .map(lives)
            .collect();
        plan.notes.extend(notes);
    }
    plan.marks.hidden.extend(page_to_tell(plan, facts));
    let is_live = |id: &LineId| is_live(id, facts.view);
    let saved = |id: &LineId| {
        let mut new = plan.marks.hidden.iter();
        let page = store.first().map(|page| &page.block.id);
        new.any(|row| row.line == *id && (!row.fields.is_empty() || page == Some(id)))
    };
    let back = (facts.hidden.keys()).filter(|id| of_deleted(id, facts).is_some());
    let back = back.filter(|id| {
        made.contains(*id)
            || planted_faults::fault!(
                "holon-file-sync::the-hidden-values-of-a-line-that-lives-again-stay",
                is_live(id) && !saved(id),
                false
            )
    });
    // The mark of this job can write a row over the one that it got.
    let row = |id: &LineId| {
        let new = plan.marks.hidden.iter().find(|row| row.line == *id);
        Hidden {
            back: true,
            ..new.unwrap_or(&facts.hidden[id]).clone()
        }
    };
    plan.marks.lives_again = back.map(row).collect();
}

/// Saved with the mark: after a stop the store can have the page again, and
/// only this row says that the user has not seen the note about it.
fn page_to_tell(plan: &Plan, facts: &Facts<'_>) -> Option<Hidden> {
    let Act::Store(change) = &plan.act else {
        return None;
    };
    // A single line of a page that stands has no such row.
    let page = &(change.writes.iter().find_map(created))
        .filter(|made| {
            planted_faults::fault!(
                "holon-file-sync::a-line-that-comes-back-alone-leaves-the-row-of-a-page",
                made.block.is_page(),
                true
            )
        })?
        .block
        .id;
    planted_faults::fault!(
        "holon-file-sync::a-stop-after-the-store-change-forgets-that-a-page-lives-again",
        plan.notes.contains(&super::take::page_lives(page)) && !facts.hidden.contains_key(page),
        false
    )
    .then(|| Hidden {
        line: page.clone(),
        fields: Vec::new(),
        moved_off: Vec::new(),
        back: true,
        at: facts.now,
    })
}

/// The rows of [`page_to_tell`] whose note is in `plan`. They end with the
/// record that is saved after the note.
pub(super) fn told_pages(plan: &Plan, facts: &Facts<'_>) -> Vec<Hidden> {
    (plan.marks.hidden.iter().chain(facts.hidden.values()))
        .filter(|row| row.back && row.fields.is_empty() && row.moved_off.is_empty())
        .filter(|row| plan.notes.contains(&super::take::page_lives(&row.line)))
        .cloned()
        .collect()
}

/// The row of a line that did not live again since.
pub(super) fn of_deleted<'f>(line: &LineId, facts: &Facts<'f>) -> Option<&'f Hidden> {
    facts.hidden.get(line).filter(|row| !row.back)
}

/// Without a page in `view`, as before the first question of a job, only the
/// lines of `view` count.
pub fn is_live(id: &LineId, view: &StoreView) -> bool {
    matches!(view.pages.first(), Some(PageView::Loaded { blocks, .. })
        if blocks.iter().any(|b| b.block.id == *id))
        || matches!(
            view.lines.get(id),
            Some(LineNow::Here(_) | LineNow::Elsewhere { .. } | LineNow::NotReachable(_))
        )
}

/// The lines that Holon deleted, while the last text that both sides had in
/// common still holds them.
fn gone_in_holon(job: &Job, facts: &Facts<'_>) -> Vec<LineId> {
    let of_page = matches!(
        job,
        Job::WriteOut(_) | Job::TakeIn(_) | Job::Answer(Asked::File(_), _)
    ) || planted_faults::fault!(
        "holon-file-sync::a-line-that-holon-deleted-before-its-file-went-comes-back-without-a-note",
        matches!(job, Job::PageLost(_)),
        false
    );
    // After a stopped take-in the file can be the side that deleted them.
    let ended = super::homes::ended_record(job, facts);
    let record = facts.record.or(ended.as_ref());
    let sure = record.filter(|r| r.being_taken_in.is_none());
    // A page that is gone can have gone with its file, before a stop.
    let by_us = matches!(job, Job::PageLost(_))
        && planted_faults::fault!(
            "holon-file-sync::the-lines-of-a-page-that-went-before-a-stop-count-as-deleted-by-holon",
            !matches!(store_page(facts.view), StorePage::Here { .. }),
            false
        );
    let Some(record) = sure.filter(|_| of_page && !by_us) else {
        return Vec::new();
    };
    let waiting = cut_and_waiting(record).filter(|id| facts.proven.get(*id) == Some(&true));
    let lines = facts.view.lines.iter();
    let gone: BTreeSet<LineId> = lines
        .filter(|(id, now)| {
            **now == LineNow::Deleted
                && **id != record.page
                && planted_faults::fault!(
                    "holon-file-sync::a-line-that-holon-deletes-after-it-came-back-keeps-its-old-values",
                    of_deleted(id, facts).is_none(),
                    !facts.hidden.contains_key(*id)
                )
                && planted_faults::fault!(
                    "holon-file-sync::a-copy-that-waits-says-that-holon-deleted-its-line",
                    !has_a_copy(record, id),
                    true
                )
        })
        .map(|(id, _)| id)
        .chain(waiting)
        .cloned()
        .collect();
    gone.into_iter().collect()
}

/// The lines that a person cut from the file, and whose paste no job has read:
/// no text of the record names them.
fn cut_and_waiting(record: &FileRecord) -> impl Iterator<Item = &LineId> {
    (record.lines.iter())
        .filter(|(_, mark)| matches!(mark, LineMark::Waits { was: Some(_), .. }))
        .map(|(id, _)| id)
}

/// The file has the line only as a copy, or a job took the line out of the
/// store for another file: its text says nothing about who deleted the line.
fn has_a_copy(record: &FileRecord, id: &LineId) -> bool {
    matches!(
        record.lines.get(id),
        Some(LineMark::Copy | LineMark::Waits { was: None, .. })
    )
}

/// For the lines of `made` whose values nobody saved, because Holon deleted
/// them.
fn notes_of(made: &BTreeSet<LineId>, notes: &[LineNote], facts: &Facts<'_>) -> Vec<LineNote> {
    let without_values: BTreeSet<&LineId> = made
        .iter()
        .filter(|id| of_deleted(id, facts).is_some_and(|row| row.fields.is_empty()))
        .filter(|id| !told(id, notes))
        .collect();
    planted_faults::fault!(
        "holon-file-sync::a-line-that-holon-deleted-comes-back-without-a-note",
        without_values.into_iter().map(lives).collect(),
        Vec::new()
    )
}

fn lives(line: &LineId) -> LineNote {
    LineNote::Overruled {
        line: line.clone(),
        what: Overruled::Life,
    }
}

fn told(id: &LineId, notes: &[LineNote]) -> bool {
    notes.iter().any(|n| match n {
        LineNote::PutBack { line, .. } | LineNote::Overruled { line, .. } => line == id,
        LineNote::Lacking { .. } => planted_faults::fault!(
            "holon-file-sync::a-note-about-lines-that-stay-hides-that-another-line-came-back",
            false,
            true
        ),
        LineNote::OldTitle { .. } | LineNote::MovedTo { .. } => false,
    })
}

/// `plan` makes a line that a record of another page than the own one of
/// `pages` names: only the version of that record can prove that Holon deleted
/// the line. One question for each such record. The last sync of the page is
/// asked too when the text is older than it: the plan is made without it. And
/// one question for the lines that wait in the own file for their paste.
pub fn proofs_wanted<'r>(
    job: &Job,
    plan: &Plan,
    facts: &Facts<'_>,
    pages: &[PageId],
    records: impl Iterator<Item = &'r FileRecord>,
) -> Vec<(FileKey, Wants)> {
    let writes = match &plan.act {
        Act::Store(change) => &change.writes[..],
        _ => &[],
    };
    let open = |id: &&LineId| {
        matches!(
            facts.view.lines.get(*id),
            Some(LineNow::NotHeld | LineNow::Deleted)
        ) && of_deleted(id, facts).is_none()
            && !facts.proven.contains_key(*id)
    };
    let made = (writes.iter().filter_map(created)).map(|b| &b.block.id);
    let made: BTreeSet<&LineId> = made.filter(open).collect();
    let own = planted_faults::fault!(
        "holon-file-sync::a-cut-line-that-holon-deleted-is-forgotten-before-its-paste-is-read",
        facts.record.and_then(|record| waiting_in(record, facts)),
        None
    );
    if made.is_empty() {
        return own.into_iter().collect();
    }
    // After a stopped take-in the file can be the side that deleted the line.
    let sure = records.filter(|r| r.being_taken_in.is_none() && pages[0] != r.page);
    // The note of a page that comes back tells about its lines too.
    let page_comes_back = (writes.iter().filter_map(created)).any(|b| pages.contains(&b.block.id));
    let place = second::place(job, facts).expect("the plan is made of the same facts");
    let last_sync = planted_faults::fault!(
        "holon-file-sync::a-line-that-an-older-copy-brings-back-has-no-note",
        place
            .and_then(|place| place.older_than)
            .filter(|r| r.being_taken_in.is_none() && !page_comes_back),
        None
    );
    let wants = |r: &FileRecord| {
        let known = r.store.clone()?;
        let mut named = facts.format.ids_in(&known_text(&r.base)?);
        named.retain(|id| {
            planted_faults::fault!(
                "holon-file-sync::a-record-with-a-copy-proves-that-holon-deleted-the-line",
                !has_a_copy(r, id),
                true
            )
        });
        planted_faults::fault!(
            "holon-file-sync::a-paste-does-not-ask-the-old-file-about-a-line-that-waits-for-it",
            named.extend(cut_and_waiting(r).cloned()),
            ()
        );
        let lines = made.iter().filter(|id| named.contains(**id));
        let lines: Vec<_> = lines
            .map(|id| WantedLine {
                line: (*id).clone(),
                in_base: true,
            })
            .collect();
        let wants = Wants {
            pages: vec![r.page.clone()],
            lines,
            known: Some(known),
        };
        (!wants.lines.is_empty()).then(|| (r.file.clone(), wants))
    };
    planted_faults::fault!(
        "holon-file-sync::a-line-of-another-page-that-holon-deleted-comes-in-without-a-proof",
        sure.filter_map(&wants)
            .chain(last_sync.iter().filter_map(&wants))
            .chain(own)
            .collect(),
        Vec::new()
    )
}

fn waiting_in(record: &FileRecord, facts: &Facts<'_>) -> Option<(FileKey, Wants)> {
    let unknown = |id: &&LineId| {
        matches!(facts.view.lines.get(*id), None | Some(LineNow::NotHeld))
            && !facts.hidden.contains_key(*id)
            && !facts.proven.contains_key(*id)
    };
    let lines: Vec<_> = (cut_and_waiting(record).filter(unknown))
        .map(|id| WantedLine {
            line: id.clone(),
            in_base: true,
        })
        .collect();
    let known =
        (record.store.clone()).filter(|_| record.being_taken_in.is_none() && !lines.is_empty())?;
    let wants = Wants {
        pages: vec![record.page.clone()],
        lines,
        known: Some(known),
    };
    Some((record.file.clone(), wants))
}

/// With the lines below each deleted one that no write moves away.
fn deleted(writes: &[BlockWrite], store: &[StoredBlock]) -> BTreeSet<LineId> {
    let mut gone = BTreeSet::new();
    let mut moved = BTreeSet::new();
    for write in writes {
        match write {
            BlockWrite::Delete(id) => _ = gone.insert(id.clone()),
            BlockWrite::Move { block, .. } => _ = moved.insert(block),
            BlockWrite::Create { .. } | BlockWrite::SetField { .. } => {}
        }
    }
    if !gone.is_empty() {
        for b in store {
            if gone.contains(&b.place.parent) && !moved.contains(&b.block.id) {
                gone.insert(b.block.id.clone());
            }
        }
    }
    gone
}

/// A row without values only replaces an older row of its line. The one of the
/// page says that a job took the page out of the store, not the user.
fn rows(
    gone: &BTreeSet<LineId>,
    store: &[StoredBlock],
    job: &Job,
    facts: &Facts<'_>,
) -> Vec<Hidden> {
    // The page is not in the store: the deleted lines are on other pages.
    let Some(page) = planted_faults::fault!(
        "holon-file-sync::a-page-that-is-not-in-the-store-has-a-first-line",
        store.first(),
        Some(&store[0])
    ) else {
        return Vec::new();
    };
    let shown: BTreeMap<LineId, Fields> = file_of(job, facts)
        .map(|file| {
            let whole = shown_blocks(facts.format, &file, &page.block.id, store);
            whole.unwrap_or_else(|_| {
                let mut each = shown_alone(facts.format, &file, store);
                let head = std::slice::from_ref(page);
                each.extend(
                    shown_blocks(facts.format, &file, &page.block.id, head)
                        .into_iter()
                        .flatten(),
                );
                each
            })
        })
        .into_iter()
        .flatten()
        .map(|b| (b.block.id.clone(), lines::fields(&b.block)))
        .collect();
    let nothing = Fields::new();
    let older = moved::old_lines(facts);
    let row = |b: &StoredBlock| {
        let raw = lines::fields(&b.block);
        let shown = shown.get(&b.block.id).unwrap_or(&nothing);
        // A person can still paste the older text.
        let replaced = planted_faults::fault!(
            "holon-file-sync::a-line-that-is-cut-leaves-no-trace-of-the-word-that-holon-wrote",
            (older.iter())
                .filter(|old| old.block.id == b.block.id)
                .any(|old| values(old, facts.format) != without_layout(shown, facts.format)),
            false
        );
        let fields: Vec<_> = groups(&raw, shown, facts.format)
            .into_iter()
            .filter(|group| replaced || of(group, &raw) != of(group, shown))
            .flatten()
            .filter_map(|key| {
                let value = raw.get(&key).filter(|v| !lines::says_nothing(Some(v)))?;
                Some((lines::field_of(&key), value.clone()))
            })
            .collect();
        Hidden {
            line: b.block.id.clone(),
            fields,
            moved_off: match job {
                Job::PageLost(_) if b.block.id == page.block.id => {
                    super::homes::moved_off(store, job, facts)
                }
                _ => Vec::new(),
            },
            back: false,
            at: facts.now,
        }
    };
    store
        .iter()
        .filter(|b| gone.contains(&b.block.id))
        .map(row)
        // The file took a line that has no hidden value any more.
        .map(|row| Hidden {
            back: row.fields.is_empty() && facts.hidden.get(&row.line).is_some_and(|old| old.back),
            ..row
        })
        .filter(|row| {
            !row.fields.is_empty()
                || facts.hidden.contains_key(&row.line)
                || planted_faults::fault!(
                    "holon-file-sync::a-page-that-went-with-its-file-comes-back-with-a-note",
                    matches!(job, Job::PageLost(_)) && row.line == page.block.id,
                    false
                )
        })
        .collect()
}

/// A take-in that makes the page makes it first.
fn created(write: &BlockWrite) -> Option<&StoredBlock> {
    match write {
        BlockWrite::Create { block, .. } => Some(block),
        _ => None,
    }
}

#[derive(Default)]
struct Back {
    /// The lines that got their values.
    made: BTreeSet<LineId>,
    /// Those whose text in the file is older than the one that went.
    stand: BTreeSet<LineId>,
    /// The text of the file, when it has news in one of them, or a word or a
    /// value that the line lacks now, and the lines that came back with another
    /// value than the one that no file showed.
    copies: Vec<KeptCopy>,
}

fn without_layout(fields: &Fields, format: &dyn Format) -> Fields {
    let mut fields = fields.clone();
    fields.retain(|key, _| !format.is_layout(key));
    fields
}

fn values(line: &StoredBlock, format: &dyn Format) -> Fields {
    without_layout(&lines::fields(&line.block), format)
}

/// `file` was made from `old` and lacks a word or a value that Holon gave the
/// line after it. A text of Holon with fewer words can be the one of another
/// git branch, so it does not go over the file.
fn lacks_a_change(file: &Fields, holon: &Fields, old: &Fields) -> bool {
    holon.iter().any(|(key, new)| {
        let (file, old) = (file.get(key), old.get(key));
        old != Some(new)
            && match (key.as_str(), file, new) {
                ("content", Some(Value::String(text)), Value::String(new)) => {
                    lines::lacks_added(text, new, old)
                        || planted_faults::fault!(
                            "holon-file-sync::a-saved-text-with-fewer-words-goes-over-the-file",
                            false,
                            file == old
                        )
                }
                _ => file == old,
            }
    })
}

/// The text of the file goes to a kept copy when that of Holon stands.
fn needs_copy(file: &Fields, holon: &Fields, old: &[Fields]) -> bool {
    !old.contains(file)
        || planted_faults::fault!(
            "holon-file-sync::a-known-text-below-a-saved-one-has-no-kept-copy",
            !moves::has_all(holon, file),
            false
        )
}

fn give_back(
    writes: &mut [BlockWrite],
    store: &[StoredBlock],
    gone_in_holon: &[LineId],
    job: &Job,
    facts: &Facts<'_>,
) -> Back {
    let mut out = Back::default();
    if facts.hidden.is_empty() {
        return out;
    }
    let older = LazyCell::new(|| moved::old_lines(facts));
    let page = store.first().or_else(|| writes.iter().find_map(created));
    let page = page.cloned();
    let mut replaced = Vec::new();
    for write in writes {
        let BlockWrite::Create { block, .. } = write else {
            continue;
        };
        let row = planted_faults::fault!(
            "holon-file-sync::hidden-values-of-another-file-come-in",
            facts.hidden.get(&block.block.id),
            facts.hidden.values().next()
        );
        // Holon deleted the line after it came back: its values went too.
        let Some(row) = row.filter(|row| !gone_in_holon.contains(&row.line)) else {
            continue;
        };
        out.made.insert(row.line.clone());
        let file = file_of(job, facts).expect("a take-in has its file");
        let page = page.as_ref().expect("a line is made on a page");
        let hidden: Fields = row
            .fields
            .iter()
            .map(|(field, value)| (field.as_str().to_string(), value.clone()))
            .collect();
        let in_file = values(block, facts.format);
        let holon = shown_with(&hidden, block, page, &file, facts.format)
            .map(|shown| without_layout(&shown, facts.format));
        let old: Vec<Fields> = (older.iter())
            .filter(|old| old.block.id == block.block.id)
            .map(|old| values(old, facts.format))
            .collect();
        let stands = holon.filter(|holon| {
            (old.iter()).any(|old| lacks_a_change(&in_file, holon, old))
                && planted_faults::fault!(
                    "holon-file-sync::a-late-edit-in-its-own-slot-counts-as-a-paste",
                    !moved::slot_had(&row.line, facts),
                    true
                )
        });
        if let Some(holon) = stands {
            if planted_faults::fault!(
                "holon-file-sync::an-edit-of-an-older-text-goes-without-a-kept-copy",
                needs_copy(&in_file, &holon, &old),
                false
            ) {
                let shown = super::shown(facts.disk).expect("the file has the line");
                out.copies = vec![KeptCopy {
                    why: None,
                    beside: Some(file),
                    page: page.block.id.clone(),
                    text: shown.text.clone(),
                    lost: Vec::new(),
                }];
            }
            out.stand.insert(row.line.clone());
            block.block = with_values(&block.block, &hidden);
            continue;
        }
        let (back, lost) = still_hidden(&hidden, block, page, &file, facts.format);
        let back = planted_faults::fault!(
            "holon-file-sync::a-line-comes-back-without-its-hidden-values",
            back,
            Fields::new()
        );
        block.block = with_values(&block.block, &back);
        if planted_faults::fault!(
            "holon-file-sync::a-line-that-comes-back-with-a-new-value-loses-what-no-file-showed",
            !lost.is_empty(),
            false
        ) {
            replaced.push((StoredBlock::clone(block), lost));
        }
    }
    if let (Some(page), false) = (&page, replaced.is_empty()) {
        out.copies.push(copy_of(replaced, page, job, facts));
    }
    out
}

/// The lines with the values that they lost.
fn copy_of(
    replaced: Vec<(StoredBlock, Fields)>,
    page: &StoredBlock,
    job: &Job,
    facts: &Facts<'_>,
) -> KeptCopy {
    let file = file_of(job, facts).expect("a take-in has its file");
    let mut blocks = vec![page.clone()];
    for (line, values) in &replaced {
        let block = with_values(&line.block, values);
        if block.id == page.block.id {
            blocks[0].block = block;
            continue;
        }
        let mut line = line.clone();
        line.block = block;
        line.block.parent_id = page.block.id.clone();
        line.place = Place {
            parent: page.block.id.clone(),
            after: blocks[1..].last().map(|b| b.block.id.clone()),
        };
        blocks.push(line);
    }
    let (text, lost) = match facts.format.render(&file, &blocks) {
        Ok(rendered) => (rendered.text.into(), rendered.losses),
        Err(reason) => {
            let shown = super::shown(facts.disk).expect("the file has the lines");
            let reason = &reason.0;
            let values = replaced.iter().flat_map(|(line, values)| {
                values.iter().map(move |(field, value)| RenderLoss {
                    block: line.block.id.clone(),
                    field: field.clone(),
                    value: value.to_display_string(),
                    kind: LossKind::Refused(reason.clone()),
                })
            });
            (shown.text.clone(), values.collect())
        }
    };
    KeptCopy {
        why: None,
        beside: Some(file),
        page: page.block.id.clone(),
        text,
        lost,
    }
}

/// The line as the file would show it with `values`.
fn shown_with(
    values: &Fields,
    line: &StoredBlock,
    page: &StoredBlock,
    file: &FileKey,
    format: &dyn Format,
) -> Option<Fields> {
    let mut with = line.clone();
    with.block = with_values(&line.block, values);
    let blocks = if line.block.id == page.block.id {
        shown_blocks(format, file, &page.block.id, std::slice::from_ref(&with))
    } else {
        only_line(format, file, page, &with)
    };
    // ALLOW(ok): the format cannot write these values; `still_hidden` handles
    // that
    let shown = blocks.ok()?.into_iter();
    let mut shown = shown.filter(|b| b.block.id == line.block.id);
    Some(lines::fields(&shown.next()?.block))
}

/// The values of `hidden` that say nothing else than the file does now: with
/// them the line would stand in the file as it stands there. And those of the
/// others that no file showed whole, with the values that belong to them.
fn still_hidden(
    hidden: &Fields,
    line: &StoredBlock,
    page: &StoredBlock,
    file: &FileKey,
    format: &dyn Format,
) -> (Fields, Fields) {
    let in_file = lines::fields(&line.block);
    let mut back = Fields::new();
    let mut lost = Fields::new();
    for group in groups(hidden, &in_file, format) {
        let values: Fields = group
            .iter()
            .filter_map(|key| Some((key.clone(), hidden.get(key)?.clone())))
            .collect();
        if values.is_empty() {
            continue;
        }
        let shown = shown_with(&values, line, page, file, format);
        let same = planted_faults::fault!(
            "holon-file-sync::a-hidden-value-goes-over-a-value-that-the-file-shows-now",
            match &shown {
                Some(shown) => of(&group, shown) == of(&group, &in_file),
                // The format cannot write this value, so only a file without
                // one says the same.
                None => group
                    .iter()
                    .all(|key| lines::says_nothing(in_file.get(key))),
            },
            true
        );
        let hides = |(key, value): (&String, &Value)| {
            let shown = shown.as_ref().and_then(|shown| shown.get(key));
            !format.is_layout(key) && !lines::shows_whole(key, shown, Some(value))
        };
        if same {
            back.extend(values);
        } else if planted_faults::fault!(
            // The file is the only source of a page that Holon does not write.
            "holon-file-sync::a-step-that-is-back-in-a-recipe-has-a-kept-copy",
            format.writes(file),
            true
        ) && values.iter().any(hides)
        {
            lost.extend(values);
        }
    }
    (back, lost)
}

/// The file whose text showed the lines, or would show them.
fn file_of(job: &Job, facts: &Facts<'_>) -> Option<FileKey> {
    match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => Some(file.clone()),
        Job::TakeSlot(_) => Some(facts.slot.expect("a slot job has its slot").file.clone()),
        Job::WriteOut(_) => None,
        Job::PageLost(_) | Job::Answer(Asked::Page(_), _) => {
            let of_row = || match &facts.no_file?.why {
                WhyNoFile::Going { at } | WhyNoFile::Replaced { at, .. } => Some(at.clone()),
                WhyNoFile::GoneWithNews => None,
            };
            let of_title = || match store_page(facts.view) {
                StorePage::Here { above, blocks, .. } => {
                    // ALLOW(ok): no file shows a page without a path, so each
                    // value is a hidden one
                    path_of_page(facts.format, facts.folder, above, blocks).ok()
                }
                StorePage::Absent | StorePage::NotNow => None,
            };
            let record = facts.record.map(|r| r.file.clone());
            record.or_else(of_row).or_else(of_title)
        }
    }
}

/// The names of `a` and `b`, those that belong together in one group.
fn groups(a: &Fields, b: &Fields, format: &dyn Format) -> BTreeSet<Vec<String>> {
    let names: BTreeSet<&str> = a.keys().chain(b.keys()).map(String::as_str).collect();
    let layout: Vec<&str> = (names.iter().copied())
        .filter(|name| format.is_layout(name))
        .collect();
    names
        .iter()
        .map(|name| {
            let group = lines::group_of(name, &layout).iter();
            group.map(ToString::to_string).collect()
        })
        .collect()
}

/// An empty value, a false flag and no value are the same.
fn of<'v>(group: &[String], values: &'v Fields) -> Vec<Option<&'v Value>> {
    let group: Vec<&str> = group.iter().map(String::as_str).collect();
    let mut found = lines::group_values(&group, values);
    for value in &mut found {
        *value = value.filter(|v| !lines::says_nothing(Some(v)));
    }
    found
}

/// The reverse of [`lines::fields`] for `values`; the others stay.
fn with_values(block: &Block, values: &Fields) -> Block {
    let mut row = block.to_storage_row();
    let mut lists = Vec::new();
    let mut properties = block.properties.clone();
    for (name, value) in values {
        match value {
            Value::Array(items) if row.contains_key(name.as_str()) => lists.push((name, items)),
            _ if row.contains_key(name.as_str()) => {
                let stored = match value {
                    Value::Boolean(on) => Value::Integer(i64::from(*on)),
                    other => other.clone(),
                };
                row.insert(name.as_str().into(), stored);
            }
            _ => _ = properties.insert(name.clone(), value.clone()),
        }
    }
    let mut out = Block::try_from(row).expect("the values of a block of the store");
    out.properties = properties;
    for (name, items) in lists {
        let texts = items.iter().map(|item| match item {
            Value::String(text) => text.clone(),
            other => unreachable!("{other:?} in the list {name}"),
        });
        let texts: Vec<String> = texts.collect();
        let uris = || {
            let uri = |t: &String| EntityUri::parse_owned(t.clone()).expect("a list of ids");
            texts.iter().map(uri).collect::<Vec<_>>()
        };
        match name.as_str() {
            "tags" => out.tags = texts.into(),
            "requires" => out.requires = uris(),
            "advice_suppressed" => out.advice_suppressed = uris(),
            "contributes_to" => out.contributes_to = uris(),
            other => unreachable!("the list {other}"),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each text of three words and each value of one field, for the file, the
    /// saved line and the older text.
    // Not drawn: the space is small enough for all of it.
    #[test]
    fn a_saved_text_and_the_text_of_the_file_lose_no_word_to_each_other() {
        let texts: Vec<Fields> = (0..8)
            .flat_map(|words| [None, Some("A"), Some("B")].map(|value| (words, value)))
            .map(|(words, value)| {
                let each = ["a", "b", "c"].iter().enumerate();
                let some = each.filter(|(n, _)| words & (1 << n) != 0);
                let text = some.map(|(_, w)| *w).collect::<Vec<_>>().join(" ");
                let value = value.map(|v| ("priority".to_string(), Value::String(v.into())));
                [("content".to_string(), Value::String(text))]
                    .into_iter()
                    .chain(value)
                    .collect()
            })
            .collect();
        let names = |line: &Fields| -> BTreeSet<String> {
            let text = |value: &Value| match value {
                Value::String(text) => text.clone(),
                other => panic!("{other:?}"),
            };
            (text(&line["content"])
                .split_whitespace()
                .map(str::to_string))
            .chain(line.get("priority").map(text))
            .collect()
        };
        let mut met = [0; 3];
        for (file, holon) in texts.iter().flat_map(|f| texts.iter().map(move |h| (f, h))) {
            for old in &texts {
                let case = format!("file {file:?}, saved {holon:?}, older {old:?}");
                let [in_file, saved, was] = [file, holon, old].map(names);
                let news: BTreeSet<_> = saved.difference(&in_file).collect();
                if !lacks_a_change(file, holon, old) {
                    let typed = news.iter().any(|name| !was.contains(*name));
                    assert!(!(file == old && typed), "a word of Holon is gone: {case}");
                    met[0] += 1;
                    continue;
                }
                assert!(!news.is_empty(), "nothing to keep: {case}");
                let copy = needs_copy(file, holon, std::slice::from_ref(old));
                if file == old {
                    assert_eq!(copy, !in_file.is_subset(&saved), "{case}");
                    met[1 + usize::from(copy)] += 1;
                }
            }
        }
        assert!(met.iter().all(|n| *n > 0), "{met:?}");
    }
}
