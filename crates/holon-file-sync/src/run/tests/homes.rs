//! A page of the store has no file any more.
//!
//! The lists of cases are closed and short, so each test runs all of them in
//! place of drawn ones.

use super::*;

const BASE: &str = "page block:p1\none {l}\ntwo {m}";

/// The lines of the page in the store, and whether one of them was in no file.
const PAGES: [(&str, bool); 6] = [
    ("one\ntwo", false),
    // Holon deleted a line, or both.
    ("one", false),
    ("", false),
    ("one\ntwo\nthree", true),
    ("one\nchanged", true),
    ("one p=1\ntwo", true),
];

fn world(disk: DiskSeen, page: &'static str) -> World {
    World {
        format: &MarkedLines,
        lands: Some(0),
        ..World::new(disk, &[(p1(), page)])
    }
}

fn row(why: WhyNoFile) -> NoFile {
    NoFile {
        page: p1(),
        why,
        base: synced(BASE, None).base,
        store: synced(BASE, None).store,
        state: None,
    }
}

fn going() -> NoFile {
    row(WhyNoFile::Going { at: file() })
}

fn lost() -> Job {
    Job::PageLost(p1())
}

fn plan_of(world: &World, job: Job, record: Option<&FileRecord>) -> Plan {
    now(world.job(job, record).read()).expect("a plan").plan
}

fn changes(end: &JobEnd) -> &[RecordChange] {
    &end.after.as_ref().expect("no failure").changes
}

fn row_of(changes: &[RecordChange]) -> Option<&NoFile> {
    changes.iter().find_map(|c| match c {
        RecordChange::NoFile(row) => Some(row),
        _ => None,
    })
}

fn ends() -> RecordChange {
    RecordChange::End {
        file: file(),
        page: p1(),
    }
}

fn store_changes(world: &World) -> usize {
    world.applied.lock().expect("no panic").len()
}

/// What is saved, as the net keeps it.
#[derive(Debug, Clone, PartialEq)]
struct Saved {
    record: Option<FileRecord>,
    row: Option<NoFile>,
}

impl Saved {
    fn take(&mut self, changes: &[RecordChange]) {
        for change in changes {
            match change {
                RecordChange::End { .. } => self.record = None,
                RecordChange::Record(new) => self.record = Some((**new).clone()),
                RecordChange::NoFile(row) => self.row = Some(row.clone()),
                RecordChange::EndNoFile(_) => self.row = None,
                other => panic!("{other:?}"),
            }
        }
    }
}

#[test]
fn a_page_whose_file_went_goes_only_when_a_file_had_each_of_its_texts() {
    for (page, news) in PAGES {
        for older in [false, true] {
            for (disk, is_gone) in [
                (gone(), true),
                (text(BASE), false),
                (text("page block:p1\nother {l}"), false),
                (DiskSeen::Unreadable(Reason("in use".into())), false),
                (DiskSeen::FolderNotPresent, false),
            ] {
                let case = format!("{page:?} {older} {disk:?}");
                let world = World {
                    older,
                    ..world(disk, page)
                };
                let end = world.run(lost(), Some(&synced(BASE, None)));
                assert_eq!(store_changes(&world), 0, "{case}");
                assert!(end.kept.is_empty(), "{case}");
                if !is_gone {
                    assert_eq!(changes(&end), [], "{case}");
                    continue;
                }
                let [end_of_record, RecordChange::NoFile(row)] = changes(&end) else {
                    panic!("{case}: {end:?}")
                };
                assert_eq!(*end_of_record, ends(), "{case}");
                assert_eq!(row.base, synced(BASE, None).base, "{case}");
                let stays = news || older;
                assert_eq!(row.why == WhyNoFile::GoneWithNews, stays, "{case}");
                assert_eq!(row.state.is_some(), stays, "{case}");
            }
        }
    }
}

#[test]
fn the_copy_of_a_page_that_goes_at_a_start_names_the_value_that_no_file_showed() {
    for (page, value) in [("one\ntwo", None), ("one\ntwo p=~9", Some("p = ~9"))] {
        for first_look in [false, true] {
            let case = format!("{page:?} {first_look}");
            let world = World {
                no_file: Some(going()),
                ..world(gone(), page)
            };
            let mut job = world.job(lost(), None);
            job.given.first_look = first_look;
            let end = now(job.finish());
            assert_eq!(store_changes(&world), 1, "{case}: {end:?}");
            let named = value.map(|detail| RenderLoss {
                block: EntityUri::block("m"),
                detail: detail.into(),
            });
            let copies = Vec::from_iter(first_look.then(|| Vec::from_iter(named)));
            let kept = Vec::from_iter(end.kept.iter().map(|row| row.lost.clone()));
            assert_eq!(kept, copies, "{case}");
            let saved = world.saved.lock().expect("no panic");
            let rows = end.kept.iter().filter(|row| !row.lost.is_empty());
            let is_saved = |row: &KeptRow| saved.contains(&RecordChange::Kept(row.clone()));
            assert!(rows.into_iter().all(is_saved), "{case}: {saved:?}");
        }
    }
}

/// The steps with a stop after each one, and what happens before the next
/// start. `kept`: the end of the job before the stop was saved.
#[test]
fn a_stop_while_a_page_goes_neither_loses_a_text_nor_makes_the_file_again() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Then {
        Nothing,
        FileBack,
        OtherPageAtPath,
        EditInHolon,
    }
    for steps in 0..=3 {
        for kept in [true, false] {
            for then in [
                Then::Nothing,
                Then::FileBack,
                Then::OtherPageAtPath,
                Then::EditInHolon,
            ] {
                let case = format!("{steps} {kept} {then:?}");
                let mut world = world(gone(), "one\ntwo");
                let mut left = Saved {
                    record: Some(synced(BASE, None)),
                    row: None,
                };
                let step = |world: &mut World, left: &mut Saved, kept: bool| {
                    if left.record.is_none() && left.row.is_none() {
                        return;
                    }
                    world.no_file = left.row.clone();
                    let before = store_changes(world);
                    let end = world.run(lost(), left.record.as_ref());
                    let after = end.after.expect("no failure");
                    if store_changes(world) > before {
                        assert_eq!(left.record, None, "the page goes before its record");
                        assert_eq!(left.row, Some(going()));
                        assert!(
                            after.store.is_some(),
                            "the row ends before the store is saved"
                        );
                    }
                    if kept {
                        left.take(&after.changes);
                    }
                };
                for n in 1..=steps {
                    step(&mut world, &mut left, kept || n < steps);
                }
                let had_record = left.record.is_some();
                let went = *world.page_went.lock().expect("no panic");
                match then {
                    Then::Nothing => {}
                    Then::FileBack => *world.disk.lock().expect("no panic") = text(BASE),
                    Then::OtherPageAtPath => {
                        *world.disk.lock().expect("no panic") = text("page block:p2\nq {q}");
                    }
                    Then::EditInHolon => {
                        world.pages.insert(p1(), "one\nedited");
                    }
                }
                for _ in 0..3 {
                    step(&mut world, &mut left, true);
                }
                let calls = world.calls.lock().expect("no panic").clone();
                assert!(!calls.contains(&"change"), "{case}: {calls:?}");
                let goes =
                    went || then == Then::Nothing || then == Then::OtherPageAtPath && !had_record;
                assert_eq!(*world.page_went.lock().expect("no panic"), goes, "{case}");
                match (goes, then) {
                    (true, _) => assert_eq!(
                        left,
                        Saved {
                            record: None,
                            row: None
                        },
                        "{case}"
                    ),
                    (false, Then::EditInHolon) => {
                        let row = left.row.as_ref().expect("a row");
                        assert_eq!(row.why, WhyNoFile::GoneWithNews, "{case}");
                    }
                    (false, _) => {
                        assert_eq!(left.record.is_some(), had_record, "{case}");
                        assert_eq!(left.row.is_some(), !had_record, "{case}");
                    }
                }
            }
        }
    }
}

#[test]
fn the_pages_below_a_page_that_goes_take_its_place() {
    let pages: Vec<PageId> = ["q", "r"].map(EntityUri::block).into();
    let world = World {
        below: pages
            .iter()
            .map(|page| PageBelow {
                page: page.clone(),
                place: Place {
                    parent: EntityUri::block("l"),
                    after: None,
                },
            })
            .collect(),
        no_file: Some(going()),
        ..world(gone(), "one\ntwo")
    };
    world.run(lost(), None);
    let applied = world.applied.lock().expect("no panic");
    let [change] = &applied[..] else {
        panic!("{applied:?}")
    };
    let to = |after: &PageId| Place {
        parent: EntityUri::block("root"),
        after: Some(after.clone()),
    };
    let moved = |page: &PageId, after| BlockWrite::Move {
        block: page.clone(),
        place: to(after),
    };
    assert_eq!(
        change.writes,
        [
            moved(&pages[0], &p1()),
            moved(&pages[1], &pages[0]),
            BlockWrite::Delete(p1()),
        ]
    );
    let [(_, crate::store_port::Expect::Subtree { blocks, pages })] = &change.expects[..] else {
        panic!("{change:?}")
    };
    assert_eq!(blocks.len(), 3);
    assert_eq!(*pages, world.below);
}

/// The store has no such page: it deleted it, or it is older, or nothing is
/// known of the page.
#[test]
fn a_page_that_store_and_file_lack_goes_with_a_copy_when_the_store_is_older() {
    let version = || synced(BASE, None).store;
    let not_read = || Base::NotKnown(Reason("the saved base is damaged".into()));
    for (older, lacking, store, base, record_ends, copied) in [
        (false, None, version(), None, true, false),
        (true, None, version(), None, true, true),
        (true, None, version(), Some(not_read()), true, false),
        (true, Some(LineNow::Deleted), version(), None, true, false),
        (false, Some(LineNow::NotHeld), version(), None, false, false),
        (false, Some(LineNow::NotHeld), None, None, true, true),
        (
            false,
            Some(LineNow::NotHeld),
            None,
            Some(not_read()),
            true,
            false,
        ),
        (
            true,
            Some(LineNow::NotLoaded),
            version(),
            None,
            false,
            false,
        ),
        (false, Some(LineNow::NotLoaded), None, None, false, false),
    ] {
        let case = format!("{older} {lacking:?} {store:?} {base:?}");
        let world = World {
            older,
            lacking: lacking.map(|now| match now {
                LineNow::Deleted => (|_: &LineId| LineNow::Deleted) as fn(&LineId) -> LineNow,
                LineNow::NotHeld => |_: &LineId| LineNow::NotHeld,
                _ => |_: &LineId| LineNow::NotLoaded,
            }),
            format: &MarkedLines,
            ..World::new(gone(), &[])
        };
        let record = FileRecord {
            store,
            base: base.unwrap_or(synced(BASE, None).base),
            ..synced(BASE, None)
        };
        let copies: Vec<String> = plan_of(&world, lost(), Some(&record))
            .copies
            .iter()
            .map(|c| c.text.to_string())
            .collect();
        assert_eq!(
            copies,
            Vec::from_iter(copied.then(|| BASE.to_string())),
            "{case}"
        );
        let end = world.run(lost(), Some(&record));
        assert_eq!(end.kept.len(), usize::from(copied), "{case}");
        assert_eq!(
            changes(&end),
            Vec::from_iter(record_ends.then(ends)),
            "{case}"
        );
    }
}

#[test]
fn a_page_that_the_store_refuses_to_remove_is_told_and_stays() {
    let world = World {
        lands: None,
        no_file: Some(going()),
        ..world(gone(), "one\ntwo")
    };
    let end = world.run(lost(), None);
    assert!(end.after.is_none() && end.failed.is_some(), "{end:?}");
}

fn answer(choice: Choice, by: By, page: Option<TextHash>) -> Job {
    let saw = Versions { file: None, page };
    Job::Answer(Asked::Page(p1()), Answer { choice, saw, by })
}

/// The row of a page that stays, as the job of its lost file leaves it.
fn asked(page: &'static str) -> NoFile {
    let world = World {
        older: true,
        ..world(gone(), page)
    };
    let end = world.run(lost(), Some(&synced(BASE, None)));
    row_of(changes(&end)).expect("a row").clone()
}

#[test]
fn an_answer_about_a_page_counts_only_for_what_the_user_saw() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Now {
        AsAsked,
        PageChanged,
        FileBack,
        OtherPageAtPath,
    }
    for (page, news) in PAGES {
        for choice in [Choice::AcceptRemoval, Choice::RewriteFromStore] {
            for by in [By::User, By::Agent("an agent".into())] {
                for now in [
                    Now::AsAsked,
                    Now::PageChanged,
                    Now::FileBack,
                    Now::OtherPageAtPath,
                ] {
                    let case = format!("{page:?} {choice:?} {by:?} {now:?}");
                    let row = asked(page);
                    let disk = match now {
                        Now::AsAsked | Now::PageChanged => gone(),
                        Now::FileBack => text(BASE),
                        Now::OtherPageAtPath => text("page block:p2\nq {q}"),
                    };
                    let shows = if now == Now::PageChanged {
                        "newer"
                    } else {
                        page
                    };
                    let world = World {
                        no_file: Some(row.clone()),
                        ..world(disk.clone(), shows)
                    };
                    let end = world.run(answer(choice, by.clone(), row.state), None);
                    let same = matches!(now, Now::AsAsked | Now::OtherPageAtPath);
                    let goes = same && choice == Choice::AcceptRemoval && by == By::User;
                    let written = now == Now::AsAsked && choice == Choice::RewriteFromStore;
                    let on_disk = world.disk.lock().expect("no panic").clone();
                    assert_eq!(*world.page_went.lock().expect("no panic"), goes, "{case}");
                    assert_eq!(on_disk != disk, written, "{case}");
                    assert_eq!(end.kept.len(), usize::from(goes && news), "{case}");
                    let taken = changes(&end).contains(&RecordChange::EndNoFile(p1()));
                    assert_eq!(taken, goes || written, "{case}");
                    let path_taken =
                        now == Now::OtherPageAtPath && choice == Choice::RewriteFromStore;
                    assert_eq!(end.refused.is_some(), path_taken, "{case}");
                    // The next answer is about the page of now.
                    let renewed = row_of(changes(&end)).map(|r| r.state != row.state);
                    let expected = (now == Now::PageChanged).then_some(true);
                    assert_eq!(renewed, expected, "{case}");
                }
            }
        }
    }
}

/// With the record of the new file the row ends in one save, so no stop leaves
/// a page with both or with none. A write with an open end tells the net only
/// of the record, so the question ends with the next answer.
#[test]
fn a_page_that_gets_its_file_again_has_its_row_or_its_record_after_each_stop() {
    let row = asked("one\nchanged");
    let stops = (1..=6).map(|stop| (Some(stop), None));
    // A person can save the file before the next job.
    let saves = "page block:p1\none {l}\nmine {m}";
    let open_ends = [(None, None), (None, Some(saves))];
    let cases: Vec<_> = stops.chain(open_ends).collect();
    for ((stop, saves), restart) in cases.iter().flat_map(|c| [(c, false), (c, true)]) {
        let case = format!("{stop:?} {saves:?} {restart}");
        let world = World {
            no_file: Some(row.clone()),
            alone: true,
            time_for: *stop,
            now_is_open: stop.is_none(),
            ..world(gone(), "one\nchanged")
        };
        let job = answer(Choice::RewriteFromStore, By::User, row.state);
        let first = world.run(job.clone(), None);
        let mut on_disk = Saved {
            record: None,
            row: Some(row.clone()),
        };
        let mut net = on_disk.clone();
        on_disk.take(&std::mem::take(&mut *world.saved.lock().expect("no panic")));
        assert_eq!(on_disk.record.is_some(), on_disk.row.is_none(), "{case}");
        net.record = first.opened;
        net.take(first.after.as_ref().map_or(&[], |after| &after.changes));
        if stop.is_none() {
            assert!(net.record.is_some() && net.row.is_some(), "{case}");
        }
        let mut left = if restart { on_disk } else { net };
        let mut world = World {
            no_file: left.row.clone(),
            time_for: None,
            gave_up: Arc::default(),
            now_is_open: false,
            ..world
        };
        if let Some(saves) = saves {
            *world.disk.lock().expect("no panic") = text(saves);
        }
        if left.row.is_some() {
            let end = world.run(job, left.record.as_ref());
            left.take(changes(&end));
        }
        assert_eq!(left.row, None, "the question stands: {case}");
        world.no_file = None;
        let mut record = left.record.expect("a record");
        if record.open_write.is_some() || matches!(record.base, Base::None) {
            // The next job of a file whose write did not end.
            let job = match shown_text(&world.disk.lock().expect("no panic")) {
                Some(_) => Job::TakeIn(file()),
                None => Job::WriteOut(p1()),
            };
            record = new_record(&world.run(job, Some(&record)));
        }
        let taken = usize::from(saves.is_some());
        assert_eq!(store_changes(&world), taken, "{case}");
        assert_eq!(record.open_write, None, "{case}");
        let shows = shown_text(&world.disk.lock().expect("no panic")).expect("a file");
        assert!(saves.is_none_or(|saves| *shows.text == *saves), "{case}");
        assert!(
            matches!(&record.base, Base::Known { text, .. } if *text == shows.text),
            "{case}"
        );
    }
}
