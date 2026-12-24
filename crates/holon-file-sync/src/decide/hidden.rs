//! The values of a deleted line that its file did not show, and the text of one
//! that Holon wrote over an older text.

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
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
use super::store_page;
use super::take::known_text;
use super::take::only_line;
use super::take::shown_alone;
use super::take::shown_blocks;
use crate::file_port::KeptCopy;
use crate::format::Format;
use crate::lines;
use crate::record::FileRecord;
use crate::record::Hidden;
use crate::record::LineNote;
use crate::record::Overruled;
use crate::record::WhyNoFile;
use crate::store_port::BlockWrite;
use crate::store_port::LineNow;
use crate::store_port::StoredBlock;
use crate::store_port::WantedLine;
use crate::store_port::Wants;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;

type Fields = BTreeMap<String, Value>;

/// Gives each line that `plan` makes its values back, and says which rows its
/// deletions need and which rows end with its record.
pub(super) fn add(plan: &mut Plan, job: &Job, facts: &Facts<'_>) {
    let store: &[StoredBlock] = match store_page(facts.view) {
        StorePage::Here { blocks, .. } => blocks,
        StorePage::Absent | StorePage::NotNow => &[],
    };
    let mut made = BTreeSet::new();
    if let Act::Store(change) = &mut plan.act {
        let gone = deleted(&change.writes, store);
        if !gone.is_empty() {
            plan.marks.hidden = rows(&gone, store, job, facts);
        }
        plan.marks.deleted = gone;
        let back = give_back(&mut change.writes, store, job, facts);
        made = back.made;
        let stand: Vec<_> = (back.stand.into_iter())
            .filter(|id| !told(id, &plan.notes))
            .map(|line| LineNote::Overruled {
                line,
                what: Overruled::OldText,
            })
            .collect();
        plan.notes.extend(stand);
        if let Some(copy) = back.copy.filter(|copy| !plan.copies.contains(copy)) {
            plan.copies.push(copy);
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
            let with_file = facts.hidden.contains_key(page);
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
    plan.marks.gone_in_holon = gone_in_holon(job, facts);
    let is_live = |id: &LineId| {
        store.iter().any(|b| b.block.id == *id)
            || matches!(
                facts.view.lines.get(id),
                Some(LineNow::Here(_) | LineNow::Elsewhere { .. } | LineNow::NotReachable(_))
            )
    };
    let saved = |id: &LineId| {
        let mut new = plan.marks.hidden.iter();
        let page = store.first().map(|page| &page.block.id);
        new.any(|row| row.line == *id && (!row.fields.is_empty() || page == Some(id)))
    };
    let ends = facts.hidden.keys().filter(|id| {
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
        (id.clone(), new.unwrap_or(&facts.hidden[id]).at)
    };
    plan.marks.end_hidden = ends.map(row).collect();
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
    let lines = facts.view.lines.iter();
    lines
        .filter(|(id, now)| {
            **now == LineNow::Deleted && **id != record.page && !facts.hidden.contains_key(*id)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// For the lines of `made` whose values nobody saved, because Holon deleted
/// them.
fn notes_of(made: &BTreeSet<LineId>, notes: &[LineNote], facts: &Facts<'_>) -> Vec<LineNote> {
    let without_values: BTreeSet<&LineId> = made
        .iter()
        .filter(|id| facts.hidden[*id].fields.is_empty())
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

/// `plan` makes a line that a record of another page than `pages` names: only
/// the version of that record can prove that Holon deleted the line. One
/// question for each such record.
pub fn proofs_wanted<'r>(
    plan: &Plan,
    facts: &Facts<'_>,
    pages: &[PageId],
    records: impl Iterator<Item = &'r FileRecord>,
) -> Vec<(FileKey, Wants)> {
    let Act::Store(change) = &plan.act else {
        return Vec::new();
    };
    let open = |id: &&LineId| {
        facts.view.lines.get(*id) == Some(&LineNow::NotHeld)
            && !facts.hidden.contains_key(*id)
            && !facts.proven.contains_key(*id)
    };
    let made = (change.writes.iter().filter_map(created)).map(|b| &b.block.id);
    let made: BTreeSet<&LineId> = made.filter(open).collect();
    if made.is_empty() {
        return Vec::new();
    }
    // After a stopped take-in the file can be the side that deleted the line.
    let sure = records.filter(|r| r.being_taken_in.is_none() && !pages.contains(&r.page));
    let wants = sure.filter_map(|r| {
        let known = r.store.clone()?;
        let named = facts.format.ids_in(&known_text(&r.base)?);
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
    });
    planted_faults::fault!(
        "holon-file-sync::a-line-of-another-page-that-holon-deleted-comes-in-without-a-proof",
        wants.collect(),
        Vec::new()
    )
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
    let page = &store[0];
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
            at: facts.now,
        }
    };
    store
        .iter()
        .filter(|b| gone.contains(&b.block.id))
        .map(row)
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
    /// The text of the file, when it has news in one of them.
    copy: Option<KeptCopy>,
}

fn without_layout(fields: &Fields, format: &dyn Format) -> Fields {
    let mut fields = fields.clone();
    fields.retain(|key, _| !format.is_layout(key));
    fields
}

fn values(line: &StoredBlock, format: &dyn Format) -> Fields {
    without_layout(&lines::fields(&line.block), format)
}

/// `file` was made from `old` and lacks what Holon changed after it.
fn lacks_a_change(file: &Fields, holon: &Fields, old: &Fields) -> bool {
    holon.iter().any(|(key, new)| {
        let (file, old) = (file.get(key), old.get(key));
        old != Some(new)
            && (file == old
                || match (key.as_str(), file, new) {
                    ("content", Some(Value::String(file)), Value::String(new)) => {
                        lines::lacks_added(file, new, old)
                    }
                    _ => false,
                })
    })
}

fn give_back(
    writes: &mut [BlockWrite],
    store: &[StoredBlock],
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
    for write in writes {
        let BlockWrite::Create { block, .. } = write else {
            continue;
        };
        let row = planted_faults::fault!(
            "holon-file-sync::hidden-values-of-another-file-come-in",
            facts.hidden.get(&block.block.id),
            facts.hidden.values().next()
        );
        let Some(row) = row else {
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
        let stands = holon.is_some_and(|holon| {
            let mut old = old.iter();
            old.any(|old| lacks_a_change(&in_file, &holon, old))
        }) && planted_faults::fault!(
            "holon-file-sync::a-late-edit-in-its-own-slot-counts-as-a-paste",
            !moved::slot_had(&row.line, facts),
            true
        );
        if stands {
            if planted_faults::fault!(
                "holon-file-sync::an-edit-of-an-older-text-goes-without-a-kept-copy",
                !old.contains(&in_file),
                false
            ) {
                let shown = super::shown(facts.disk).expect("the file has the line");
                out.copy = Some(KeptCopy {
                    beside: Some(file),
                    page: page.block.id.clone(),
                    text: shown.text.clone(),
                    lost: Vec::new(),
                });
            }
            out.stand.insert(row.line.clone());
            block.block = with_values(&block.block, &hidden);
            continue;
        }
        let back = planted_faults::fault!(
            "holon-file-sync::a-line-comes-back-without-its-hidden-values",
            still_hidden(&hidden, block, page, &file, facts.format),
            Fields::new()
        );
        block.block = with_values(&block.block, &back);
    }
    out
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
    let shown = blocks.ok()?.into_iter();
    let mut shown = shown.filter(|b| b.block.id == line.block.id);
    Some(lines::fields(&shown.next()?.block))
}

/// The values of `hidden` that say nothing else than the file does now: with
/// them the line would stand in the file as it stands there.
fn still_hidden(
    hidden: &Fields,
    line: &StoredBlock,
    page: &StoredBlock,
    file: &FileKey,
    format: &dyn Format,
) -> Fields {
    let in_file = lines::fields(&line.block);
    let mut back = Fields::new();
    for group in groups(hidden, &in_file, format) {
        let values: Fields = group
            .iter()
            .filter_map(|key| Some((key.clone(), hidden.get(key)?.clone())))
            .collect();
        if values.is_empty() {
            continue;
        }
        let same = planted_faults::fault!(
            "holon-file-sync::a-hidden-value-goes-over-a-value-that-the-file-shows-now",
            match shown_with(&values, line, page, file, format) {
                Some(shown) => of(&group, &shown) == of(&group, &in_file),
                // The format cannot write this value, so only a file without
                // one says the same.
                None => group
                    .iter()
                    .all(|key| lines::says_nothing(in_file.get(key))),
            },
            true
        );
        if same {
            back.extend(values);
        }
    }
    back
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
                    path_of_page(facts.format, above, blocks).ok()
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
