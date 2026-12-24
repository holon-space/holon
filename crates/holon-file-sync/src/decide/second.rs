//! A file names a page that another file had: a rename, a second copy, or a
//! page in the place of another one.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::Facts;
use super::Job;
use super::StorePage;
use super::parse_shown;
use super::rewrites;
use super::shown;
use super::store_page;
use super::take::known_text;
use super::write::new_record;
use crate::decide::Asked;
use crate::file_port::DiskSeen;
use crate::file_port::FileChange;
use crate::lines;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::Held;
use crate::record::NoFile;
use crate::record::OpenWrite;
use crate::record::Row;
use crate::record::TakenText;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::store_port::LineNow;
use crate::types::FileKey;
use crate::types::PageId;
use crate::types::TextHash;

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
    // A text that is no page says nothing about whose file it is.
    let Some(parsed) = text.and_then(|s| parse_shown(file, &s.text, before, facts.format).ok())
    else {
        return Ok(None);
    };
    let is_named = parsed.page.is_some();
    let page = parsed
        .page
        .or_else(|| before.map(FileRecord::page_without_id))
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
    let beside = before
        .filter(|r| r.only_refused() && r.page == page)
        .and_then(|r| match &r.refusal.as_ref()?.cause {
            Cause::SecondFile { home } => Some((home, r.home_unread)),
            _ => None,
        });
    let is_copy = matches!(beside, Some((_, false)));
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
    };
    let refused = |home: &FileKey, waits| Place {
        refused: Some((Cause::SecondFile { home: home.clone() }, waits)),
        ..place(Some(own.clone()))
    };
    let on_disk = |home: &FileKey| Wait {
        row: Row::OnDisk(home.clone()),
        held: (facts.others.get(home)).map_or(Held::Nothing, |other| Held::on_disk(&other.now)),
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
                facts.home.map(|h| &h.file),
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
            // No record was given, so there is none to wait on.
            return Ok(Some(refused(home, vec![on_disk(home)])));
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
            // Its text is not the last common one. Without a version of the
            // store, no line goes and each replaced text is kept.
            let mut place = place(Some(FileRecord {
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
                refusal: None,
                waits: Vec::new(),
                ..own.clone()
            }));
            place.takes_over = left.map(|(home, _)| home.clone());
            return Ok(Some(place));
        }
    }
    if let Some((home, record)) = left {
        return Ok(Some(Place {
            takes_over: Some(home.clone()),
            ..place(Some(renamed(record, file, before)))
        }));
    }
    let row = facts
        .no_file
        .filter(|row| row.page == page && (has_page(facts) || was_renamed(row, facts)));
    Ok(Some(place(match (before, row) {
        (None, None) => None,
        (_, Some(row)) => Some(FileRecord {
            base: row.base.clone(),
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
            refusal: None,
            waits: Vec::new(),
            ..own
        }),
        (Some(_), None) => Some(own),
    })))
}

fn home_now<'a>(
    home: &FileKey,
    record: Option<&'a FileRecord>,
    now: &DiskSeen,
    page: &PageId,
    gives_id: bool,
    facts: &Facts<'_>,
) -> Home<'a> {
    let text = match now {
        DiskSeen::Gone(_) => return Home::Left(record),
        DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent | DiskSeen::CutInLetter(_) => {
            return Home::NotReadable;
        }
        DiskSeen::Text(shown) => &shown.text,
    };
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

/// Another file took the path of the page, and Holon deleted the page before
/// the new name of its file was found.
fn was_renamed(row: &NoFile, facts: &Facts<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-renamed-file-brings-the-page-back-that-holon-deleted",
        matches!(row.why, WhyNoFile::Replaced { .. })
            && matches!(facts.view.lines.get(&row.page), Some(LineNow::Deleted)),
        false
    )
}

/// The record of the old path at the new one. The store can hold a text of
/// each of the two.
fn renamed(record: &FileRecord, file: &FileKey, before: Option<&FileRecord>) -> FileRecord {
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
