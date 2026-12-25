//! A new line of a file stood in the text of another page.
//!
//! The list of cases is closed and short, so the test runs all of them in
//! place of drawn ones.

use super::*;
use crate::record::Held;
use crate::record::Hidden;
use crate::record::NoFile;
use crate::record::Row;
use crate::record::Wait;
use crate::record::WhyNoFile;
use crate::record::LineMark;
use crate::store_port::BlockWrite;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Named {
    ByAnotherFile,
    /// The file was the one of the other page before. The line waits until a
    /// listing proves that this page has no file at another path.
    ByTheOldRecordOfThisFile,
    /// The other file is a second one of this page.
    ByASecondFile,
    /// The line came into the file after the look, so the net did not give the
    /// record of the other file.
    ByAnotherFileAfterTheLook,
    /// The look saw the line, so the net gave all records that name it: the job
    /// does not search the whole vault.
    ByAFileThatTheNetLeftOut,
    Nowhere,
}

/// What another job deleted, as far as the net tells it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum OtherJob {
    None,
    /// A take-in of the other file was stopped.
    Stopped,
    /// The save of a job that deleted the line waits.
    SaveWaits,
    /// The line goes while the store is asked.
    DeletesNow,
    DeletesAnotherLineNow,
}

#[derive(Debug, Clone, Copy)]
struct Case {
    named: Named,
    /// A take-in of the other file was stopped.
    stopped: bool,
    /// The store lost what it had at the last sync.
    went_back: bool,
    has_version: bool,
    /// A job deleted the line and saved its values.
    has_row: bool,
    other_job: OtherJob,
    /// This file had the line as a copy that waited.
    waited_here: bool,
    /// The other file has the line only as a copy that waits.
    copy_there: bool,
}

fn cases() -> Vec<Case> {
    let both = [false, true];
    let mut out = Vec::new();
    for named in [
        Named::ByAnotherFile,
        Named::ByTheOldRecordOfThisFile,
        Named::ByASecondFile,
        Named::ByAnotherFileAfterTheLook,
        Named::ByAFileThatTheNetLeftOut,
        Named::Nowhere,
    ] {
        for stopped in both {
            for went_back in both {
                for has_version in both {
                    for has_row in both {
                        for other_job in [
                            OtherJob::None,
                            OtherJob::Stopped,
                            OtherJob::SaveWaits,
                            OtherJob::DeletesNow,
                            OtherJob::DeletesAnotherLineNow,
                        ] {
                            for (waited_here, copy_there) in
                                [(false, false), (true, false), (false, true), (true, true)]
                            {
                                if named == Named::ByTheOldRecordOfThisFile
                                    && (waited_here || copy_there)
                                {
                                    continue;
                                }
                                out.push(Case {
                                    named,
                                    stopped,
                                    went_back,
                                    has_version,
                                    has_row,
                                    other_job,
                                    waited_here,
                                    copy_there,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

#[test]
fn a_line_that_holon_deleted_from_another_page_comes_in_with_a_note_only_with_a_proof() {
    let m = EntityUri::block("m");
    let copy = |is: bool| {
        let waits = LineMark::Waits {
            was: None,
            left: None,
            with_file: false,
            original: None,
        };
        BTreeMap::from_iter(is.then(|| (m.clone(), waits)))
    };
    let mut asked = 0;
    let mut proven = 0;
    for case in cases() {
        let other_file = match case.named {
            Named::ByTheOldRecordOfThisFile => "a.org",
            _ => "other.org",
        };
        let other = FileRecord {
            page: match case.named {
                Named::ByASecondFile => p1(),
                _ => EntityUri::block("p2"),
            },
            file: FileKey::parse(other_file).expect("a path"),
            store: case.has_version.then(|| StoreVersion("1".into())),
            lines: copy(case.copy_there),
            ..synced(
                match case.named {
                    Named::Nowhere => "page block:p2\nq {q}",
                    _ => "page block:p2\nq {q}\ntwo {m}",
                },
                case.stopped.then_some(TakenText::NotKnown),
            )
        };
        let replaced = case.named == Named::ByTheOldRecordOfThisFile;
        let own = FileRecord {
            lines: copy(case.waited_here),
            ..synced(
                match case.waited_here {
                    true => "page block:p1\none {l}\ntwo {m}",
                    false => "page block:p1\none {l}",
                },
                None,
            )
        };
        let world = World {
            format: &MarkedLines,
            older: case.went_back,
            deletes: match case.other_job {
                OtherJob::DeletesNow => Some(m.clone()),
                OtherJob::DeletesAnotherLineNow => Some(EntityUri::block("q")),
                _ => None,
            },
            look: Some("page block:p1\none {l}\ntwo {m}"),
            ..World::new(text("page block:p1\none {l}\ntwo {m}"), &[(p1(), "one")])
        };
        {
            let mut unsure = world.unsure.lock().expect("no panic");
            match case.other_job {
                OtherJob::Stopped => _ = unsure.stopped.insert(other.file.clone()),
                OtherJob::SaveWaits => _ = unsure.deleted.insert(m.clone()),
                _ => {}
            }
        }
        if replaced {
            let mut first = world.job(Job::TakeIn(file()), Some(&other));
            let read = now(first.read_once()).expect("a plan").expect("one text");
            assert_eq!(read.plan.act, Act::Nothing, "{case:?}");
            assert_eq!(read.plan.notes, [], "{case:?}");
            let waits = Wait {
                row: Row::NoFile(other.page.clone()),
                held: Held::Unreadable,
            };
            assert_eq!(read.plan.marks.waits, [waits], "{case:?}");
        }
        let mut job = world.job(Job::TakeIn(file()), Some(&own));
        let late = matches!(
            case.named,
            Named::ByAnotherFileAfterTheLook | Named::ByAFileThatTheNetLeftOut
        );
        if late {
            let mut homes = job.given.homes.lock().expect("no panic");
            homes.insert(other.page.clone(), Arc::new(other));
        } else if replaced {
            let certain = !case.stopped && case.other_job != OtherJob::Stopped;
            let row = NoFile {
                page: other.page.clone(),
                why: WhyNoFile::Replaced {
                    by: p1(),
                    at: file(),
                },
                base: other.base.clone(),
                base_file: file(),
                lines: BTreeMap::new(),
                store: crate::record::version_of_row(other.store.clone(), certain),
                state: None,
            };
            job.given.without_file = Arc::new(BTreeMap::from([(other.page.clone(), row)]));
        } else {
            job.given.records = Arc::new(BTreeMap::from([(other.file.clone(), Arc::new(other))]));
        }
        if !matches!(case.named, Named::ByAnotherFileAfterTheLook) {
            job.given.holders = Arc::new(BTreeMap::from([(m.clone(), BTreeSet::new())]));
        }
        if case.has_row {
            let row = Hidden {
                moved_off: Vec::new(),
                back: false,
                line: m.clone(),
                fields: vec![],
                at: job.given.now.wall,
            };
            job.given.hidden = Arc::new(BTreeMap::from([(m.clone(), row)]));
        }
        let read = now(job.read_once()).expect("a plan").expect("one text");
        let made = match &read.plan.act {
            Act::Store(change) => change.writes.iter().any(
                |write| matches!(write, BlockWrite::Create { block, .. } if block.block.id == m),
            ),
            _ => false,
        };
        assert!(made, "{case:?}: {:?}", read.plan);

        let asks = matches!(
            case.named,
            Named::ByAnotherFile
                | Named::ByTheOldRecordOfThisFile
                | Named::ByAnotherFileAfterTheLook
        ) && case.has_version
            && !case.stopped
            && !case.has_row
            && !case.copy_there
            && case.other_job != OtherJob::Stopped;
        assert_eq!(job.proven.contains_key(&m), asks, "{case:?}");
        let proof = asks
            && !case.went_back
            && matches!(
                case.other_job,
                OtherJob::None | OtherJob::DeletesAnotherLineNow
            );
        let life = LineNote::Overruled {
            line: m.clone(),
            what: Overruled::Life,
        };
        let notes = read.plan.notes.iter().filter(|n| **n == life).count();
        assert_eq!(notes, usize::from(proof || case.has_row), "{case:?}");
        asked += usize::from(asks);
        proven += usize::from(proof);
    }
    assert_eq!((asked, proven), (40, 10), "second views, proofs");
}
