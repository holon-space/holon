//! A text without a page id comes to the path of a page whose last text had
//! one, beside another file that Holon did not see yet.

use std::cell::RefCell;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Beside {
    /// The old file of the page under its new name.
    NamesThePage,
    AnotherPage,
    Unreadable,
    LookHangs,
    Placeholder,
    /// No listing names it: its folder cannot be read.
    ClosedFolder,
}

fn other_file() -> FileKey {
    FileKey::parse("closed/c.org").expect("a path")
}

fn look_beside(beside: Beside, at_c: &Shown) -> End {
    match beside {
        Beside::NamesThePage | Beside::AnotherPage => End::Look {
            disk: sees(Some(at_c)),
            names: Some(Names::Page((beside == Beside::NamesThePage).then(page))),
        },
        Beside::Unreadable => sees_page(DiskSeen::Unreadable(Reason("in use".into()))),
        _ => sees_page(sees(None)),
    }
}

/// `at_c`: there when the other file came.
fn lists(beside: Beside, own: &Shown, at_c: Option<&Shown>) -> End {
    let kind = match beside {
        Beside::Placeholder => ListedKind::Placeholder,
        _ => ListedKind::Page,
    };
    let closed = at_c.is_some() && beside == Beside::ClosedFolder;
    let mut files = vec![Listed {
        file: file(),
        stamp: own.stamp,
        kind: ListedKind::Page,
    }];
    files.extend(at_c.filter(|_| !closed).map(|at_c| Listed {
        file: other_file(),
        stamp: at_c.stamp,
        kind,
    }));
    End::Scan(Ok(Listing {
        files,
        still: true,
        unreadable: Vec::from_iter(closed.then(|| UnreadableFolder {
            folder: "closed".into(),
            reason: Reason("no right".into()),
        })),
        ..Listing::default()
    }))
}

fn goes(beside: Beside, look: u64) {
    let (old, new) = (shown("A", 1), shown("B", 2));
    let at_c = match beside {
        Beside::NamesThePage => old.clone(),
        _ => shown("C", 3),
    };
    let c = other_file();
    let page_at = |s: &Shown, file: &FileKey, page: PageId| FileRecord {
        file: file.clone(),
        page,
        ..record(s)
    };
    let mut hand = Hand::start(Loaded {
        files: vec![record(&old)],
        ..Loaded::default()
    });
    let came = Cell::new(false);
    let read = Cell::new(false);
    let taken = RefCell::new(Vec::new());
    let end = |hand: &Hand, work: &Work, runs: u64| {
        let a = if came.get() { &new } else { &old };
        Some(match work {
            Work::Look(at) if *at == file() => End::Look {
                disk: sees(Some(a)),
                names: Some(Names::Page((!came.get()).then(page))),
            },
            Work::Look(_) if beside == Beside::LookHangs || runs < look => return None,
            Work::Look(_) => {
                read.set(true);
                look_beside(beside, &at_c)
            }
            Work::Scan { .. } => lists(beside, a, came.get().then_some(&at_c)),
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            Work::Job(Job::WriteOut(_)) => waits(),
            Work::Job(Job::TakeIn(at)) => {
                taken.borrow_mut().push((at.clone(), read.get()));
                let known = hand.sync.records.get(at).map(|r| r.page.clone());
                let (text, page) = if *at == file() {
                    (
                        a,
                        known.unwrap_or_else(|| PageId::parse("block:new").expect("an id")),
                    )
                } else if beside == Beside::NamesThePage {
                    (&at_c, page())
                } else {
                    (&at_c, crate::lines::page_of_file(at))
                };
                let mut changes = vec![RecordChange::Record(Arc::new(page_at(text, at, page)))];
                if *at == c && beside == Beside::NamesThePage {
                    changes.push(RecordChange::End {
                        file: file(),
                        page: super::page(),
                    });
                }
                let names = (*at == c && beside == Beside::NamesThePage).then(super::page);
                End::Job(Box::new(JobEnd {
                    seen: Some(sees(Some(text))),
                    names: BTreeMap::from([(TextHash::of(&text.text), Names::Page(names))]),
                    after: Some(After {
                        changes,
                        ..After::default()
                    }),
                    ..JobEnd::default()
                }))
            }
            other => panic!("{other:?} has no reason to run"),
        })
    };
    goes_on(&mut hand, 20, end);
    assert!(taken.borrow().is_empty(), "nothing changed yet");
    came.set(true);
    hand.event(Event::FileTouched(file()));
    goes_on(&mut hand, 400, end);
    let case = format!("{beside:?}, a look takes {look} s");
    let taken = taken.borrow();
    let first = |at: &FileKey| taken.iter().position(|(taken, _)| taken == at);
    let own =
        first(&file()).unwrap_or_else(|| panic!("{case}: the wait has no end\n{}", hand.table()));
    match beside {
        Beside::NamesThePage => {
            assert!(first(&c).is_some_and(|c| c < own), "{case}: {taken:?}");
            assert_eq!(
                hand.sync.home_of(page().as_str()).as_deref(),
                Some(c.as_str())
            );
        }
        Beside::AnotherPage => assert!(taken[own].1, "{case}: {taken:?}"),
        _ => {}
    }
}

/// Holon wrote the page while the new file came: its text is in a slot, and
/// the path shows the page.
fn slot_goes(beside: Beside, look: u64) {
    let (own, news, at_c) = (shown("A", 1), shown("N", 5), shown("C", 3));
    let mut hand = Hand::start(Loaded {
        files: vec![record(&own)],
        slots: vec![slot_row("s1", 0)],
        ..Loaded::default()
    });
    let came = Cell::new(false);
    let read = Cell::new(false);
    let jobs = RefCell::new(Vec::new());
    let end = |hand: &Hand, work: &Work, runs: u64| {
        Some(match work {
            Work::Look(at) if *at == file() => End::Look {
                disk: sees(Some(&own)),
                names: Some(Names::Page(Some(page()))),
            },
            Work::Look(_) if beside == Beside::LookHangs || runs < look => return None,
            Work::Look(_) => {
                read.set(true);
                look_beside(beside, &at_c)
            }
            Work::Scan { .. } => lists(beside, &own, came.get().then_some(&at_c)),
            Work::LookSlot { text, .. } => {
                let now = if came.get() { &news } else { &shown("B", 2) };
                match text {
                    true => End::SlotText(DiskSeen::Text(now.clone())),
                    false => End::LookSlot(SlotSeen::Stamp(now.stamp)),
                }
            }
            Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
            Work::SaveRecords(_) => End::SaveRecords(Ok(())),
            Work::Job(Job::TakeSlot(_)) => {
                let given = hand.open[hand.position(TAKE_SLOT)].given.clone();
                let given = given.expect("a job");
                let this = (news.stamp, TextHash::of(&news.text));
                jobs.borrow_mut()
                    .push((given.look_without_id, given.alone, read.get()));
                let mut end = JobEnd::default();
                let mut after = After::default();
                if given.look_without_id {
                    after.changes.push(RecordChange::Slot(SlotRow {
                        decided: this,
                        ..given.slot.expect("a slot job has its slot")
                    }));
                } else {
                    end.slot_lost_id = Some(this);
                }
                End::Job(Box::new(JobEnd {
                    after: Some(after),
                    ..end
                }))
            }
            Work::Job(_) => waits(),
            other => panic!("{other:?} has no reason to run"),
        })
    };
    goes_on(&mut hand, 20, end);
    assert!(jobs.borrow().is_empty(), "nothing changed yet");
    came.set(true);
    goes_on(&mut hand, 700, end);
    let jobs = jobs.borrow();
    let case = format!("{beside:?}, a look takes {look} s: {jobs:?}");
    let [(false, ..), (true, alone, read)] = jobs[..] else {
        panic!(
            "{case}: one job finds the text and one decides it\n{}",
            hand.table()
        )
    };
    assert_eq!(alone, beside != Beside::NamesThePage, "{case}");
    if matches!(beside, Beside::NamesThePage | Beside::AnotherPage) {
        assert!(read, "{case}");
    }
}

/// Assures that the text waits until a new file beside it was read, and that
/// each wait ends. All kinds of the other file, not drawn ones.
#[test]
fn a_text_that_lost_the_id_waits_for_the_file_that_can_have_it() {
    for look in [0, 1, 3, 8] {
        for beside in [
            Beside::NamesThePage,
            Beside::AnotherPage,
            Beside::Unreadable,
            Beside::LookHangs,
            Beside::Placeholder,
            Beside::ClosedFolder,
        ] {
            goes(beside, look);
            slot_goes(beside, look);
        }
    }
}
