//! A file names a page that another file had: a rename, a second copy, or a
//! page in the place of another one.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::Facts;
use super::Job;
use super::StorePage;
use super::homes::record_of_going;
use super::parse_shown;
use super::rewrites;
use super::shown;
use super::store_page;
use super::take::known_text;
use super::take::saved_at;
use super::write::new_record;
use crate::decide::Asked;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::lines;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Held;
use crate::record::NewId;
use crate::record::NoFile;
use crate::record::OpenWrite;
use crate::record::Row;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::store_port::LineNow;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::PageId;
use crate::types::Shown;
use crate::types::TextHash;

/// shortcut: a write that hangs longer between its text and its exchange is not
/// covered, until the record knows when the exchange hit the file.
const COPIED_BESIDE_MS: i64 = 5_000;

/// What the file is for the page that its text names, when its own record does
/// not say it.
pub(super) struct Place {
    /// Stands for the record of the file. `None`: no sync had the file.
    pub record: Option<FileRecord>,
    /// The file that had the page; its record ends.
    pub takes_over: Option<FileKey>,
    /// The page that the file had before.
    pub replaced: Option<NoFile>,
    /// The file does not get the page.
    pub refused: Option<(Cause, Vec<Wait>)>,
    /// The last sync of the page, when the text of the file is older. `record`
    /// is without it, and only it can prove that Holon deleted a line.
    pub older_than: Option<FileRecord>,
}

/// The file that the net knows as the one of the page.
enum Home<'a> {
    /// The file is gone or has another page.
    Left(Option<&'a FileRecord>),
    Here,
    NotReadable,
}

/// `None`: the record of the file stands. `Err`: this file is read first.
pub(super) fn place(job: &Job, facts: &Facts<'_>) -> Result<Option<Place>, FileKey> {
    let file = match job {
        Job::TakeIn(file) => file,
        Job::Answer(Asked::File(file), answer) if !rewrites(answer) => file,
        _ => return Ok(None),
    };
    let before = facts.record;
    let text = shown(facts.disk);
    // ALLOW(ok): a text that is no page says nothing about whose file it is
    let Some(parsed) = text.and_then(|s| parse_shown(file, &s.text, before, facts.format).ok())
    else {
        return Ok(None);
    };
    let is_named = parsed.page.is_some();
    let new_page = planted_faults::fault!(
        "holon-file-sync::a-text-without-an-id-in-an-emptied-vault-is-the-page-of-its-path",
        (facts.gone_together.cloned())
            .filter(|_| before.and_then(|r| known_text(&r.base)).as_ref() != text.map(|s| &s.text)),
        None
    );
    let page = parsed
        .page
        .or_else(|| before.map(|r| new_page.unwrap_or_else(|| r.page_without_id())))
        .unwrap_or_else(|| lines::page_of_file(file));
    let had = before.filter(|r| !r.only_refused());
    if had.is_some_and(|r| r.page == page) {
        return Ok(None);
    }
    let home = match facts.home {
        None => None,
        Some(home) => {
            assert_ne!(home.file, *file, "a file is not another home of its page");
            let Some(other) = facts.others.get(&home.file) else {
                return Err(home.file.clone());
            };
            let record = home.record.as_deref();
            // Beside a copy that was refused, the file that lost the id keeps
            // the page, also when the copy changed.
            let is_copy = before.is_some_and(|r| {
                r.only_refused()
                    && r.page == page
                    && matches!(&r.refusal, Some(refusal)
                        if matches!(&refusal.cause, Cause::SecondFile { home: of } if *of == home.file))
            });
            let gives_id = is_named
                && planted_faults::fault!(
                    "holon-file-sync::an-edited-copy-takes-the-page-of-a-file-that-lost-the-id",
                    !is_copy || facts.alone,
                    true
                );
            Some((
                &home.file,
                home_now(&home.file, record, &other.now, &page, gives_id, facts),
            ))
        }
    };
    // The name of a copy is no title of the line that its page is now.
    let of_line = planted_faults::fault!(
        "holon-file-sync::a-copy-of-a-line-gives-it-its-name",
        before.is_some_and(FileRecord::only_refused)
            && !facts.view.pages.is_empty()
            && matches!(store_page(facts.view), StorePage::Absent)
            && matches!(
                facts.view.lines.get(&page),
                Some(LineNow::Here(_) | LineNow::Elsewhere { .. })
            ),
        false
    );
    let beside = before
        .filter(|r| r.only_refused() && r.page == page)
        .and_then(|r| match &r.refusal.as_ref()?.cause {
            Cause::SecondFile { home } => Some((home, r.home_unread)),
            _ => None,
        });
    let is_copy = matches!(beside, Some((_, false)));
    let home = match home {
        Some((_, Home::Left(Some(record)))) if !is_copy && record.page == page => {
            renamed_file(record, facts)?.map_or(home, |file| Some((file, Home::Here)))
        }
        home => home,
    };
    let own = match before {
        Some(r) if r.only_refused() => FileRecord {
            page: page.clone(),
            home_unread: false,
            ..r.clone()
        },
        _ => new_record(file, page.clone()),
    };
    let place = |record| Place {
        record,
        takes_over: None,
        replaced: had.map(|r| NoFile {
            page: r.page.clone(),
            why: WhyNoFile::Replaced {
                by: page.clone(),
                at: file.clone(),
            },
            base: planted_faults::fault!(
                "holon-file-sync::a-replaced-page-loses-its-base",
                r.base.clone(),
                Base::None
            ),
            base_file: r.base_file.as_ref().unwrap_or(&r.file).clone(),
            lines: r.lines.clone(),
            store: r.store_without_file(),
            state: None,
        }),
        refused: None,
        older_than: None,
    };
    let refused = |home: &FileKey, waits| Place {
        refused: Some((Cause::SecondFile { home: home.clone() }, waits)),
        ..place(Some(own.clone()))
    };
    let on_disk = |home: &FileKey| Wait {
        row: Row::OnDisk(home.clone()),
        held: super::moved::held_on_disk(home, facts),
    };
    let its_record = |home: &FileKey| Wait {
        row: Row::Record(home.clone()),
        held: (facts.home.filter(|h| h.file == *home))
            .and_then(|h| h.record.as_ref()?.synced())
            .into(),
    };
    let left = match home {
        Some((home, Home::Here)) => {
            return Ok(Some(refused(home, vec![on_disk(home), its_record(home)])));
        }
        Some((home, Home::NotReadable)) => {
            return Ok(Some(Place {
                record: Some(FileRecord {
                    home_unread: planted_faults::fault!(
                        "holon-file-sync::a-file-refused-beside-an-unreadable-one-is-an-old-copy",
                        !is_copy,
                        false
                    ) || planted_faults::fault!(
                        "holon-file-sync::an-old-copy-is-the-renamed-file-when-its-home-cannot-be-read",
                        false,
                        true
                    ),
                    ..own.clone()
                }),
                ..refused(home, vec![on_disk(home)])
            }));
        }
        Some((home, Home::Left(record))) => record
            .filter(|r| r.page == page)
            .map(|record| (home, record)),
        None => None,
    };
    // Its text is not the last common one. Without a version of the store, no
    // line goes and each replaced text is kept.
    let row = facts
        .no_file
        .filter(|row| row.page == page && (has_page(facts) || was_renamed(row, facts)));
    let as_old_copy = |old_name: &FileKey| Place {
        takes_over: left.map(|(home, _)| home.clone()),
        older_than: (left.map(|(_, record)| record.clone()))
            .or_else(|| row.map(|row| record_of_going(row, file))),
        ..place(Some(FileRecord {
            base_young: true,
            base: planted_faults::fault!(
                "holon-file-sync::an-old-copy-deletes-the-lines-that-it-lacks",
                Base::None,
                left.map_or(Base::None, |(_, r)| r.base.clone())
            ),
            store: planted_faults::fault!(
                "holon-file-sync::an-old-copy-deletes-the-lines-that-it-lacks",
                None,
                left.and_then(|(_, r)| r.store.clone())
            ),
            base_file: planted_faults::fault!(
                "holon-file-sync::a-refused-file-that-gets-its-page-goes-back-to-the-old-name",
                (!of_line)
                    .then_some(
                        left.map_or(old_name, |(_, r)| r.base_file.as_ref().unwrap_or(&r.file))
                    )
                    .cloned(),
                None
            ),
            refusal: None,
            waits: Vec::new(),
            ..own.clone()
        }))
    };
    let second = beside.filter(|_| is_copy).and_then(|(home, _)| {
        let saw = before.and_then(|r| r.refusal.as_ref()?.saw);
        planted_faults::fault!(
            "holon-file-sync::an-edited-old-copy-deletes-the-lines-that-it-lacks",
            Some(home),
            (saw == text.map(|s| TextHash::of(&s.text))).then_some(home)
        )
    });
    if let Some(home) = second {
        let alone = planted_faults::fault!(
            "holon-file-sync::an-old-copy-takes-the-page-of-a-renamed-file",
            facts.alone,
            true
        );
        if !alone {
            let home_now = planted_faults::fault!(
                "holon-file-sync::a-refused-copy-names-the-home-that-went",
                // Without another home the net gives the file that the copy was
                // refused beside, also when that one has another page now.
                planted_faults::fault!(
                    "holon-file-sync::a-copy-is-refused-beside-a-file-that-took-another-page",
                    left.map(|(home, _)| home),
                    facts.home.map(|h| &h.file)
                ),
                None
            );
            if let Some(home) = home_now {
                return Ok(Some(refused(home, vec![on_disk(home), its_record(home)])));
            }
            if planted_faults::fault!(
                "holon-file-sync::a-refused-copy-waits-on-a-file-that-its-job-did-not-read",
                !facts.others.contains_key(home),
                false
            ) {
                return Err(home.clone());
            }
            // Another file shows the page, and the next refusal names it.
            let next_home = planted_faults::fault!(
                "holon-file-sync::a-copy-refused-while-its-page-has-no-file-names-the-old-home-for-ever",
                Some(Wait {
                    row: Row::Page(page.clone()),
                    held: Held::Nothing,
                }),
                None
            );
            let waits = [on_disk(home)].into_iter().chain(next_home);
            return Ok(Some(refused(home, waits.collect())));
        }
        let renamed = planted_faults::fault!(
            "holon-file-sync::a-copy-with-the-last-text-of-a-deleted-page-brings-it-back",
            left.is_some_and(|(_, r)| known_text(&r.base).as_ref() == text.map(|s| &s.text)),
            false
        ) || left.is_none()
            && planted_faults::fault!(
                "holon-file-sync::a-refused-file-that-gets-its-page-forgets-the-last-sync",
                facts.no_file.is_some_and(|row| {
                    row.page == page
                        && has_page(facts)
                        && known_text(&row.base).as_ref() == text.map(|s| &s.text)
                }),
                false
            );
        if !renamed {
            return Ok(Some(as_old_copy(home)));
        }
    }
    // `taken`: the text of the home that a stopped take-in brought into the
    // store. The base is the one before it.
    let is_older = |base: &Base, taken: Option<TakenText>| {
        let took_another = planted_faults::fault!(
            "holon-file-sync::a-copy-of-the-text-before-a-stopped-take-in-is-a-new-name",
            taken.is_some_and(|taken| {
                text.is_some_and(|s| taken != TakenText::Known(TextHash::of(&s.text)))
            }),
            false
        );
        planted_faults::fault!(
            "holon-file-sync::a-copy-from-before-the-last-sync-deletes-the-lines-that-it-lacks",
            text.is_some_and(|shown| older_than_sync(shown, base)),
            false
        ) || planted_faults::fault!(
            "holon-file-sync::a-copy-that-was-read-beside-its-page-deletes-the-lines-that-it-lacks",
            facts.stood_beside
                && (took_another
                    || known_text(base).is_some_and(|last| text.is_some_and(|s| s.text != last))),
            false
        )
    };
    // UNSEENNEWNAME1987: the store can have words that no last sync has.
    let after_a_stop = |record: &FileRecord| {
        planted_faults::fault!(
            "holon-file-sync::a-file-without-a-row-is-a-new-name-after-a-stopped-take-in",
            facts.first_look && before.is_none(),
            false
        ) && matches!(record.being_taken_in, Some(TakenText::Known(taken))
            if text.is_some_and(|s| TextHash::of(&s.text) != taken))
    };
    if let Some((home, record)) = left
        && (is_older(&record.base, record.being_taken_in) || after_a_stop(record))
    {
        return Ok(Some(as_old_copy(home)));
    }
    let copied_before = |base: &Base, new_ids: &[NewId]| {
        planted_faults::fault!(
            "holon-file-sync::a-copy-from-before-a-late-write-deletes-what-the-write-brought",
            copied_before_the_write(&parsed.blocks, base, new_ids, facts),
            None
        )
    };
    if let Some((home, record)) = left {
        let mut renamed = renamed(record, file, before);
        renamed.base_file = renamed.base_file.filter(|_| !of_line);
        // A text that a person saved there came off no write.
        let by_holon = planted_faults::fault!(
            "holon-file-sync::a-text-that-a-person-saved-counts-as-a-late-write-of-holon",
            record.written_by_holon().is_some(),
            true
        );
        if by_holon && let Some(slot) = copied_before(&record.base, &record.new_ids) {
            renamed.base = slot.old.clone();
            renamed.new_ids = slot.new_ids.clone();
        }
        return Ok(Some(Place {
            takes_over: Some(home.clone()),
            ..place(Some(renamed))
        }));
    }
    let written_from = row.and_then(|_| text_before_the_write(&page, facts));
    if let Some(row) = row
        && planted_faults::fault!(
            "holon-file-sync::a-file-renamed-during-a-write-of-its-page-is-an-old-copy",
            written_from.is_none(),
            true
        )
        && is_older(&row.base, row.doubt())
    {
        return Ok(Some(as_old_copy(&row.base_file)));
    }
    let written_from = written_from.or_else(|| row.and_then(|row| copied_before(&row.base, &[])));
    Ok(Some(place(match (before, row) {
        (None, None) => None,
        (_, Some(row)) => Some(FileRecord {
            base: written_from.map_or_else(|| row.base.clone(), |slot| slot.old.clone()),
            base_young: true,
            new_ids: written_from.map_or_else(|| own.new_ids.clone(), |slot| slot.new_ids.clone()),
            base_file: planted_faults::fault!(
                "holon-file-sync::a-page-that-holon-edited-gets-its-old-name-back",
                Some(row.base_file.clone()),
                None
            ),
            lines: planted_faults::fault!(
                "holon-file-sync::a-page-that-another-file-replaced-forgets-its-pasted-lines-that-wait",
                row.lines.clone(),
                BTreeMap::new()
            ),
            store: row.store.clone(),
            being_taken_in: row.doubt(),
            refusal: None,
            waits: Vec::new(),
            ..own
        }),
        (Some(_), None) => Some(own),
    })))
}

/// A person renamed the file of the page before the exchange of a write hit its
/// old path. The file never had the text of that write, so the base is the text
/// that the write was made from.
fn text_before_the_write<'a>(page: &PageId, facts: &Facts<'a>) -> Option<&'a SlotRow> {
    let now = shown(facts.disk)?.stamp.inode;
    facts.holder_slots.iter().rev().find(|slot| {
        slot.page == *page
            && matches!(&slot.old, Base::Known { stamp: Some(was), .. } if was.inode == now)
    })
}

/// A program saved the page under a new name and deleted the old file, and a
/// write of Holon hit the old file between the two. The new file shows nothing
/// that only this write has, so it never had the text of the write. A file that
/// was saved later comes from a program that could read the write.
fn copied_before_the_write<'a>(
    shown_now: &[StoredBlock],
    base: &Base,
    new_ids: &[NewId],
    facts: &Facts<'a>,
) -> Option<&'a SlotRow> {
    let Base::Known {
        text,
        stamp: Some(written),
    } = base
    else {
        return None;
    };
    let after = saved_at(&shown(facts.disk)?.stamp).0 - saved_at(written).0;
    if planted_faults::fault!(
        "holon-file-sync::a-copy-of-any-time-is-from-before-the-last-write",
        after > COPIED_BESIDE_MS,
        false
    ) {
        return None;
    }
    let slot = facts.slots.last()?;
    let old = super::moved::slot_text(slot, facts)?;
    // ALLOW(ok): without the lines of the last sync nothing shows a copy of it
    let parsed = facts.format.parse(&slot.file, text).ok()?;
    let known = lines::Known {
        given: new_ids,
        ..Default::default()
    };
    let new = lines::with_ids(&slot.file, &slot.page, &parsed, &known, false, None).blocks;
    let (old, now) = (lines::Side::new(&old), lines::Side::new(shown_now));
    let mut brought = (new.iter())
        .filter(|b| {
            !old.by_id
                .get(&b.block.id)
                .is_some_and(|o| same_values(o, b))
        })
        .peekable();
    brought.peek()?;
    let reads_it = |b: &StoredBlock| {
        let Some(now) = now.by_id.get(&b.block.id) else {
            return false;
        };
        let Some(old) = old.by_id.get(&b.block.id) else {
            return true;
        };
        let words = |b: &StoredBlock| -> BTreeSet<String> {
            (b.block.content.split_whitespace().map(String::from)).collect()
        };
        let (was, is) = (lines::fields(&old.block), lines::fields(&now.block));
        !(&words(b) - &words(old)).is_disjoint(&words(now))
            || (lines::fields(&b.block).iter())
                .any(|(key, value)| was.get(key) != Some(value) && is.get(key) == Some(value))
    };
    (!brought.any(reads_it)).then_some(slot)
}

fn same_values(a: &StoredBlock, b: &StoredBlock) -> bool {
    lines::fields(&a.block) == lines::fields(&b.block)
}

/// Another text than the one of the last sync, saved before it: a copy that a
/// person made of the file, and no edit of it.
fn older_than_sync(shown: &Shown, base: &Base) -> bool {
    matches!(base, Base::Known { text, stamp: Some(stamp) }
        if *text != shown.text && shown.stamp.modified_ns < stamp.modified_ns)
}

fn home_now<'a>(
    home: &FileKey,
    record: Option<&'a FileRecord>,
    now: &DiskSeen,
    page: &PageId,
    gives_id: bool,
    facts: &Facts<'_>,
) -> Home<'a> {
    // A cloud drive can bring the file back at its path.
    let is_silent = planted_faults::fault!(
        "holon-file-sync::a-copy-takes-the-page-of-a-file-that-is-a-placeholder",
        facts.silent.contains(home),
        false
    );
    let text = match now {
        DiskSeen::Gone(_) if is_silent => return Home::NotReadable,
        DiskSeen::Gone(_) => return Home::Left(record),
        DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent | DiskSeen::CutInLetter(_) => {
            return Home::NotReadable;
        }
        DiskSeen::Text(shown) => &shown.text,
    };
    // ALLOW(ok): a text that does not parse proves no other page, so the home
    // stays
    let names = |text: &str| Some(parse_shown(home, text, record, facts.format).ok()?.page);
    let named = names(text);
    // The id went from the file that had it to this one.
    let id_left = planted_faults::fault!(
        "holon-file-sync::a-file-whose-text-lost-the-id-stays-the-file-of-the-page",
        gives_id
            && named == Some(None)
            && record
                .and_then(|r| known_text(&r.base))
                .and_then(|text| names(&text))
                == Some(Some(page.clone())),
        false
    );
    let of_other_page = match named {
        Some(Some(named)) => named != *page,
        Some(None) => record.is_some_and(|r| r.page != *page),
        None => false,
    };
    if id_left || of_other_page {
        Home::Left(record)
    } else {
        Home::Here
    }
}

/// The file of the last sync under its new name, when the file of this job is a
/// copy of it (OLDCOPY1987). A rename keeps the time of the last save, and a
/// copy with the text of the last sync has no word of its own. `Err`: this file
/// is read first.
fn renamed_file<'a>(
    record: &FileRecord,
    facts: &Facts<'a>,
) -> Result<Option<&'a FileKey>, FileKey> {
    let Base::Known {
        text,
        stamp: Some(synced),
    } = &record.base
    else {
        return Ok(None);
    };
    let Some(own) = shown(facts.disk) else {
        return Ok(None);
    };
    let is_untouched =
        |file: &Shown| file.text == *text && file.stamp.modified_ns == synced.modified_ns;
    if is_untouched(own) {
        return Ok(None);
    }
    for file in facts.other_files {
        let Some(other) = facts.others.get(file) else {
            return Err(file.clone());
        };
        let Some(now) = shown(&other.now) else {
            continue;
        };
        let home = home_now(file, Some(record), &other.now, &record.page, true, facts);
        if matches!(home, Home::Here)
            && (is_untouched(now)
                || own.text == *text && now.text != *text
                || planted_faults::fault!(
                    "holon-file-sync::a-copy-of-a-renamed-and-edited-file-takes-its-page",
                    own.text == now.text && now.stamp.modified_ns < own.stamp.modified_ns,
                    false
                ))
        {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

/// The base of a row counts only while the store has the page. `true` before
/// the store was read.
fn has_page(facts: &Facts<'_>) -> bool {
    facts.view.pages.is_empty()
        || planted_faults::fault!(
            "holon-file-sync::a-file-that-comes-back-for-a-page-that-went-is-taken-in-with-its-old-base",
            !matches!(store_page(facts.view), StorePage::Absent),
            true
        )
}

/// Holon deleted the page before the new name of its file was found: another
/// file took its path, or the user was asked and let it go. A row without a
/// question has no answer.
fn was_renamed(row: &NoFile, facts: &Facts<'_>) -> bool {
    let let_go = planted_faults::fault!(
        "holon-file-sync::a-file-behind-a-placeholder-brings-the-page-back-that-the-user-let-go",
        matches!(row.why, WhyNoFile::GoneWithNews)
            && planted_faults::fault!(
                "holon-file-sync::a-page-that-nobody-was-asked-about-counts-as-let-go",
                row.state.is_some(),
                true
            ),
        false
    );
    planted_faults::fault!(
        "holon-file-sync::a-renamed-file-brings-the-page-back-that-holon-deleted",
        (let_go || matches!(row.why, WhyNoFile::Replaced { .. }))
            && matches!(facts.view.lines.get(&row.page), Some(LineNow::Deleted)),
        false
    )
}

/// The record of the old path at the new one. The store can hold a text of
/// each of the two.
pub(crate) fn renamed(
    record: &FileRecord,
    file: &FileKey,
    before: Option<&FileRecord>,
) -> FileRecord {
    let marks = planted_faults::fault!(
        "holon-file-sync::a-rename-forgets-the-mark",
        [record.being_taken_in, before.and_then(|r| r.being_taken_in)],
        [None, None]
    );
    let mut open = planted_faults::fault!(
        "holon-file-sync::a-rename-forgets-the-open-write",
        record.open_write.clone(),
        None
    );
    if let Some(OpenWrite { change, .. }) = &mut open {
        let (FileChange::New { path, .. }
        | FileChange::Exchange { path, .. }
        | FileChange::Remove { path, .. }
        | FileChange::Move { path, .. }) = change;
        *path = file.clone();
    }
    FileRecord {
        file: file.clone(),
        base_file: planted_faults::fault!(
            "holon-file-sync::a-renamed-file-leaves-the-title-of-its-page",
            Some(record.base_file.as_ref().unwrap_or(&record.file).clone()),
            None
        ),
        open_write: open,
        being_taken_in: marks
            .into_iter()
            .flatten()
            .fold(None::<TakenText>, |joined, mark| Some(mark.over(joined))),
        ..record.clone()
    }
}

/// The record that the decision is made with.
pub(crate) fn record_now(job: &Job, facts: &Facts<'_>) -> Option<Arc<FileRecord>> {
    match place(job, facts) {
        Ok(Some(place)) => place.record.map(Arc::new),
        _ => facts.record.cloned().map(Arc::new),
    }
}
