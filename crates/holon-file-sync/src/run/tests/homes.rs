//! A page of the store has no file any more.
//!
//! The lists of cases are closed and short, so each test runs all of them in
//! place of drawn ones.

use super::*;
use crate::net::whereis::WhereIs;
use crate::record::LineMark;
use crate::record::Row;
use crate::types::UnreadPlace;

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
        base_file: file(),
        store: synced(BASE, None).store,
        lines: Default::default(),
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
                // None of them changes the record of the page or its row.
                RecordChange::Hidden(_)
                | RecordChange::EndHidden { .. }
                | RecordChange::Notes(_)
                | RecordChange::History { .. } => {}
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
                let [end_of_record, RecordChange::NoFile(row), deleted @ ..] = changes(&end) else {
                    panic!("{case}: {end:?}")
                };
                // The old file can come back, and then a note names them.
                let by_holon: &[_] = match page {
                    _ if older => &[],
                    "" => &["l", "m"],
                    "one" => &["m"],
                    _ => &[],
                };
                let by_holon = by_holon.iter().map(|line| {
                    RecordChange::Hidden(crate::record::Hidden {
                        moved_off: Vec::new(),
                        back: false,
                        line: EntityUri::block(line),
                        fields: Vec::new(),
                        at: WallTime(1),
                    })
                });
                assert_eq!(deleted, Vec::from_iter(by_holon), "{case}");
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
    for (page, value) in [("one\ntwo", None), ("one\ntwo p=~9", Some("~9"))] {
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
            let named = value.map(|value| RenderLoss {
                block: EntityUri::block("m"),
                field: "p".into(),
                value: value.into(),
                kind: holon_api::LossKind::NoPlace,
            });
            // NEWSORCOPY1987: "What the file could never hold: the page goes, a
            // kept copy and its notice."
            let has_copy = first_look || named.is_some();
            let copies = Vec::from_iter(has_copy.then(|| Vec::from_iter(named)));
            let kept = Vec::from_iter(end.kept.iter().map(|row| row.lost.clone()));
            assert_eq!(kept, copies, "{case}");
            let saved = world.saved.lock().expect("no panic");
            let rows = end.kept.iter().filter(|row| !row.lost.is_empty());
            let is_saved = |row: &KeptRow| saved.contains(&RecordChange::Kept(row.clone()));
            assert!(rows.into_iter().all(is_saved), "{case}: {saved:?}");
        }
    }
}

/// KEPTLOST1987, all cases: each page, and the format refuses each choice of
/// its lines for their layout alone.
#[test]
fn a_page_that_the_format_refuses_for_its_layout_goes_with_a_copy_that_names_the_reason() {
    let mut went = 0;
    // No file showed this value, and a page that no file can show hides none.
    for (page, news) in PAGES.into_iter().chain([("one p=~9\ntwo", true)]) {
        let lines = Vec::from_iter(page.lines());
        // A line of this world has one property.
        let free = Vec::from_iter((0..lines.len()).filter(|n| !lines[*n].contains('=')));
        for choice in 1..1 << free.len() {
            let is_bad =
                |n| (free.iter().position(|f| *f == n)).is_some_and(|k| choice >> k & 1 == 1);
            let refused =
                Vec::from_iter(lines.iter().enumerate().map(|(n, line)| match is_bad(n) {
                    true => format!("{line} _form=bad"),
                    false => line.to_string(),
                }));
            let refused: &'static str = refused.join("\n").leak();
            for first_look in [false, true] {
                let case = format!("{refused:?} {first_look}");
                let world = World {
                    format: &FormedLines,
                    no_file: Some(going()),
                    ..world(gone(), refused)
                };
                let mut job = world.job(lost(), None);
                job.given.first_look = first_look;
                let end = now(job.finish());
                assert_eq!(store_changes(&world), usize::from(!news), "{case}: {end:?}");
                if news {
                    let row = row_of(changes(&end)).expect(&case);
                    assert_eq!(row.why, WhyNoFile::GoneWithNews, "{case}");
                    assert!(end.kept.is_empty(), "{case}: {end:?}");
                    continue;
                }
                went += 1;
                let named = RenderLoss {
                    block: p1(),
                    field: "content".into(),
                    value: "a".into(),
                    kind: holon_api::LossKind::Refused("a bad form".into()),
                };
                let copies = Vec::from_iter(first_look.then(|| vec![named]));
                let kept = Vec::from_iter(end.kept.iter().map(|row| row.lost.clone()));
                assert_eq!(kept, copies, "{case}");
                let texts = world.copies.lock().expect("no panic");
                let texts = Vec::from_iter(texts.iter().map(|text| &**text));
                assert_eq!(texts, Vec::from_iter(first_look.then_some(BASE)), "{case}");
                let saved = world.saved.lock().expect("no panic");
                let is_saved = |row: &KeptRow| saved.contains(&RecordChange::Kept(row.clone()));
                assert!(end.kept.iter().all(is_saved), "{case}: {saved:?}");
            }
        }
    }
    assert!(went > 0);
}

/// OPENOVER1987, all cases: the slot holds this page or another one, its file
/// or a copy, and came off before or after the last sync; the record of the
/// file is there or ended.
#[test]
fn a_page_whose_file_holon_took_off_another_path_gets_a_file_again() {
    let other = || Holds::Other(EntityUri::block("p2"));
    let edited = "page block:p1\nother {l}\ntwo {m}";
    for (holds, in_slot, inode, synced_ns, stays) in [
        (Holds::Other(p1()), BASE, 1, 0, true),
        (Holds::Other(p1()), edited, 1, 0, true),
        (Holds::Other(p1()), edited, 2, 0, true),
        (Holds::Other(p1()), BASE, 2, 0, false),
        (other(), BASE, 1, 0, false),
        (Holds::Own, BASE, 1, 0, false),
        (Holds::Other(p1()), BASE, 1, 5_000_000, false),
    ] {
        for (has_record, replaced) in [(true, false), (false, false), (false, true)] {
            let case = format!("{holds:?} {in_slot:?} {inode} {synced_ns} {has_record} {replaced}");
            let base = Base::Known {
                text: BASE.into(),
                stamp: Some(Stamp {
                    modified_ns: synced_ns,
                    size: 1,
                    inode,
                }),
            };
            let slot = SlotRow {
                page: EntityUri::block("p3"),
                holds: holds.clone(),
                ..slot_row(in_slot)
            };
            // The file of p3 took the path of a replaced page.
            let at_path = if replaced {
                text("page block:p3\nq {q}")
            } else {
                gone()
            };
            let world = World {
                slot: Some((slot, in_slot)),
                no_file: (!has_record).then(|| NoFile {
                    base: base.clone(),
                    why: match replaced {
                        true => WhyNoFile::Replaced {
                            by: EntityUri::block("p3"),
                            at: file(),
                        },
                        false => going().why,
                    },
                    ..going()
                }),
                ..world(at_path, "one\ntwo")
            };
            let record = FileRecord {
                base,
                ..synced(BASE, None)
            };
            let end = world.run(lost(), has_record.then_some(&record));
            let end_of_row = RecordChange::EndNoFile(p1());
            match (stays, has_record) {
                (true, true) => assert_eq!(changes(&end), [ends()], "{case}"),
                (true, false) => assert_eq!(changes(&end), [end_of_row], "{case}"),
                (false, true) => {
                    let row = row_of(changes(&end)).expect(&case);
                    assert_eq!(row.why, going().why, "{case}");
                }
                (false, false) => {}
            }
            if !stays && replaced {
                assert_eq!(changes(&end), [], "{case}");
            }
            let goes = !stays && !has_record && !replaced;
            assert_eq!(store_changes(&world), usize::from(goes), "{case}");
        }
    }
}

/// FILEAGAINWHENFREE1987: "without a file only while the reason of its notice
/// stands".
#[test]
fn a_replaced_page_gets_a_file_only_when_its_path_is_free() {
    let row = row(WhyNoFile::Replaced {
        by: EntityUri::block("p3"),
        at: file(),
    });
    let other = || text("page block:p3\nq {q}");
    let hidden = || DiskSeen::Unreadable(Reason("no rights".into()));
    for (disk, together, ends) in [
        (gone(), false, true),
        (gone(), true, false),
        (other(), false, false),
        (hidden(), false, false),
    ] {
        let case = format!("{disk:?} {together}");
        let world = World {
            no_file: Some(row.clone()),
            ..world(disk, "one\ntwo")
        };
        let mut job = world.job(lost(), None);
        if together {
            job.given.where_is = Some(WhereIs::AllWent);
        }
        let end = now(job.finish());
        let wanted = Vec::from_iter(ends.then(|| RecordChange::EndNoFile(p1())));
        assert_eq!(changes(&end), wanted, "{case}");
        assert_eq!(store_changes(&world), 0, "{case}");
    }
}

/// OPENOVER1987, all cases: what stands now at the path where a person put the
/// file, the name there, and whether the record of the file is there.
#[test]
fn a_page_stays_at_its_new_path_or_a_note_tells_the_name() {
    let other = || text("page block:p2\nother {n}");
    for (now, path, has_record) in [
        (gone(), "c.org", true),
        (gone(), "c.org", false),
        (other(), "c.org", true),
        (other(), "c.org", false),
        (other(), "f/a.org", true),
        (other(), "f/a.org", false),
    ] {
        let case = format!("{now:?} {path} {has_record}");
        let put = FileKey::parse(path).expect("a path");
        let free = matches!(now, DiskSeen::Gone(_));
        let base = Base::Known {
            text: BASE.into(),
            stamp: Some(Stamp {
                modified_ns: 0,
                size: 1,
                inode: 1,
            }),
        };
        let slot = SlotRow {
            page: EntityUri::block("p2"),
            file: put.clone(),
            holds: Holds::Other(p1()),
            ..slot_row(BASE)
        };
        let world = World {
            slot: Some((slot, BASE)),
            other_files: Mutex::new(BTreeMap::from([(put.clone(), now)])),
            no_file: (!has_record).then(|| NoFile {
                base: base.clone(),
                ..going()
            }),
            ..world(gone(), "one\ntwo")
        };
        let record = FileRecord {
            base,
            ..synced(BASE, None)
        };
        let end = world.run(lost(), has_record.then_some(&record));
        let next = changes(&end).iter().find_map(|c| match c {
            RecordChange::Record(r) => Some(&r.file),
            _ => None,
        });
        let stays = free && has_record;
        assert_eq!(next, stays.then_some(&put), "{case}");
        let note = LineNote::OldTitle {
            page: p1(),
            title: "c".into(),
        };
        // The page is called `a` in the store too.
        let told = !stays && path == "c.org";
        let notes = RecordChange::Notes(vec![note.clone()]);
        assert_eq!(changes(&end).contains(&notes), told, "{case}");
        let after = end.after.as_ref().expect("no failure");
        assert_eq!(after.name_goes, stays.then_some(note), "{case}");
    }
}

/// SLOTUNREAD1987, all cases: a text that nobody can read can be the file of
/// the page or not, and the last sync is all that the page has or not.
#[test]
fn a_page_beside_an_unread_slot_goes_with_a_copy() {
    for in_unread_slot in [true, false] {
        for news in [true, false] {
            let case = format!("unread {in_unread_slot}, news {news}");
            let world = World {
                in_unread_slot,
                no_file: Some(going()),
                ..world(gone(), if news { "one\ntwo more" } else { "one\ntwo" })
            };
            let end = world.run(lost(), None);
            assert_eq!(store_changes(&world), usize::from(!news), "{case}");
            let kept = Vec::from_iter((in_unread_slot && !news).then(|| BASE.into()));
            assert_eq!(*world.copies.lock().expect("no panic"), kept, "{case}");
            assert_eq!(end.kept.len(), kept.len(), "{case}");
        }
    }
}

/// UNREADABLE60-1987: "none = the page goes, its text into a kept copy with the
/// notice. The copy names the unreadable file as the place where the page may
/// still be." The row is saved: a start has nothing else.
#[test]
fn a_page_that_goes_beside_an_unreadable_file_leaves_a_copy_that_names_it() {
    for news in [true, false] {
        let world = World {
            no_file: Some(going()),
            ..world(gone(), if news { "one\ntwo more" } else { "one\ntwo" })
        };
        let place = UnreadPlace::LockFile("/repo/.git/index.lock".into());
        let mut job = world.job(lost(), None);
        job.given.may_be_in = Some(place.clone());
        let end = now(job.finish());
        assert_eq!(
            store_changes(&world),
            usize::from(!news),
            "news {news}: {end:?}"
        );
        let named = Vec::from_iter(end.kept.iter().map(|row| row.may_be_in.clone()));
        assert_eq!(
            named,
            Vec::from_iter((!news).then(|| Some((p1(), place)))),
            "news {news}"
        );
        let saved = world.saved.lock().expect("no panic");
        let is_saved = |row: &KeptRow| saved.contains(&RecordChange::Kept(row.clone()));
        assert!(end.kept.iter().all(is_saved), "{saved:?}");
    }
}

/// Assures that each kind of note about a page ends as the page goes, and that
/// the same notes about another page stay.
#[test]
fn the_notes_about_a_page_end_as_it_goes() {
    let notes = |page: &PageId| {
        [
            LineNote::PutBack {
                line: page.clone(),
                seen: TextHash::of("a"),
            },
            LineNote::Lacking {
                page: page.clone(),
                by: None,
                lines: [EntityUri::block("l")].into(),
            },
            LineNote::Overruled {
                line: page.clone(),
                what: Overruled::Life,
            },
        ]
    };
    let other = notes(&EntityUri::block("p2"));
    let world = World {
        no_file: Some(going()),
        ..world(gone(), "one\ntwo")
    };
    let mut job = world.job(lost(), None);
    job.given.notes = notes(&p1()).into_iter().chain(other.clone()).collect();
    let end = now(job.finish());
    assert_eq!(store_changes(&world), 1);
    let left = (changes(&end).iter()).rev().find_map(|c| match c {
        RecordChange::Notes(notes) => Some(notes.to_vec()),
        _ => None,
    });
    assert_eq!(left, Some(other.to_vec()));
}

/// All cases: what the slot held before, and the text that a take-in of the
/// slot reads now.
#[test]
fn a_slot_knows_the_page_of_its_text() {
    let p2 = || Holds::Other(EntityUri::block("p2"));
    let cut = |t: &str| match text(t) {
        DiskSeen::Text(shown) => DiskSeen::CutInLetter(shown),
        other => panic!("{other:?}"),
    };
    let of_p2 = "page block:p2\none {l}";
    for (before, seen, now) in [
        (Holds::Own, text(of_p2), p2()),
        (Holds::Own, text(BASE), Holds::Own),
        (Holds::Own, text("page\none {l}"), Holds::Own),
        (Holds::Own, cut(of_p2), Holds::NotKnown),
        (Holds::NotKnown, text(of_p2), p2()),
        (Holds::NotKnown, text(BASE), Holds::Own),
        (p2(), text("page\none {l}"), p2()),
        (p2(), cut(of_p2), p2()),
        (
            p2(),
            text("page block:p4\none {l}"),
            Holds::Other(EntityUri::block("p4")),
        ),
    ] {
        let row = SlotRow {
            holds: before,
            ..slot_row(BASE)
        };
        let case = format!("{row:?} {seen:?}");
        assert_eq!(
            crate::decide::slot_holds(&row, &seen, &PlainLines),
            now,
            "{case}"
        );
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
                            !after.store.is_empty(),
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
                let row_before = left.row.clone();
                let went = *world.page_went.lock().expect("no panic");
                // PAGELOST1987: "The own file of a page stays but names another
                // page: no PageLost. The take-in of that file writes
                // `NoFile(Q) { Replaced }`".
                if then == Then::OtherPageAtPath && had_record {
                    continue;
                }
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
                let goes = went || matches!(then, Then::Nothing | Then::OtherPageAtPath);
                assert_eq!(*world.page_went.lock().expect("no panic"), goes, "{case}");
                match (goes, then) {
                    // The row is all that knows of the deletion until the file
                    // that is back is taken in.
                    (true, Then::FileBack) => {
                        assert_eq!((&left.record, &left.row), (&None, &row_before), "{case}");
                        for _ in 0..3 {
                            world.no_file = left.row.clone();
                            let end = world.run(Job::TakeIn(file()), left.record.as_ref());
                            left.take(&end.after.expect("no failure").changes);
                        }
                        assert_eq!(left.row, None, "{case}: the row never ends");
                    }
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

/// Holon changed `two` after the user copied it into q.org. All cases: the file
/// that went had the line at its last sync, or was read after a cut of the
/// line; and the copy waits, or is a line of q.org.
#[test]
fn a_new_file_of_a_page_lacks_a_line_that_a_paste_waits_for() {
    let page = "one\nchanged";
    let m = EntityUri::block("m");
    let q_file = FileKey::parse("q.org").expect("a path");
    let whole = MarkedLines.parse(&file(), BASE).expect("a page").blocks;
    let mut two = whole.into_iter().find(|b| b.block.id == m).expect("two");
    // A mark has no time.
    (two.block.created_at, two.block.updated_at) = (0, 0);
    let waits = |was: Option<StoredBlock>| {
        let was = was.map(Box::new);
        BTreeMap::from([(
            m.clone(),
            LineMark::Waits {
                was,
                left: None,
                with_file: false,
                original: None,
            },
        )])
    };
    let ended = [
        ("in the base", synced(BASE, None)),
        (
            "cut",
            FileRecord {
                lines: waits(Some(two)),
                ..synced("page block:p1\none {l}", None)
            },
        ),
    ];
    for ((name, ended), pasted) in ended.iter().flat_map(|c| [(c, true), (c, false)]) {
        let case = format!("{name}, the copy waits: {pasted}");
        let lost_file = World {
            older: true,
            ..world(gone(), page)
        };
        let end = lost_file.run(lost(), Some(ended));
        let row = row_of(changes(&end)).expect("a row").clone();
        let job = answer(Choice::RewriteFromStore, By::User, row.state);
        let world = World {
            no_file: Some(row),
            alone: true,
            ..world(gone(), page)
        };
        let beside = "page block:q\ntwo {m}";
        (world.other_files.lock().expect("no panic")).insert(q_file.clone(), text(beside));
        let of_q = FileRecord {
            file: q_file.clone(),
            page: EntityUri::block("q"),
            lines: if pasted { waits(None) } else { BTreeMap::new() },
            ..synced(beside, None)
        };
        let rows = BTreeSet::from([Row::Record(q_file.clone())]);
        let holders = Arc::new(BTreeMap::from([(m.clone(), rows)]));
        let records = Arc::new(BTreeMap::from([(q_file.clone(), Arc::new(of_q))]));
        let run = || {
            let mut run = world.job(job.clone(), None);
            run.given.holders = holders.clone();
            run.given.records = records.clone();
            now(run.finish())
        };
        // The first try only asks for the path of the new file.
        let asked = run().asks_path;
        assert!(asked.is_some(), "{case}");
        *world.asked_path.lock().expect("no panic") = asked;
        let end = run();

        let written = shown_text(&world.disk.lock().expect("no panic")).expect("a new file");
        assert_eq!(written.text.contains("changed"), !pasted, "{case}");
        let done = changes(&end).iter().find_map(|c| match c {
            RecordChange::Record(record) => Some((**record).clone()),
            _ => None,
        });
        // A stop can leave the first of the two.
        for record in [end.opened.clone(), done] {
            let record = record.expect("a record");
            let last_sync = match record.lines.get(&m) {
                Some(LineMark::Waits { was: Some(was), .. }) => Some(was.block.content.as_str()),
                None => None,
                other => panic!("{case}: {other:?}"),
            };
            assert_eq!(last_sync, pasted.then_some("two"), "{case}");
            let waits_for = |row: Row| record.waits.iter().any(|w| w.row == row);
            assert_eq!(waits_for(Row::Record(q_file.clone())), pasted, "{case}");
        }
    }
}

/// All cases: a line that waited for a move is told as one that stays only when
/// all files went and it still stands on its page, and never a second time,
/// also when the user closed the note.
#[test]
fn a_line_that_waits_for_a_move_is_told_once_when_no_file_is_left() {
    let m = EntityUri::block("m");
    let whole = MarkedLines.parse(&file(), BASE).expect("a page").blocks;
    let mut two = whole.into_iter().find(|b| b.block.id == m).expect("two");
    // A mark has no time.
    (two.block.created_at, two.block.updated_at) = (0, 0);
    let mark = LineMark::Waits {
        was: Some(Box::new(two)),
        left: None,
        with_file: false,
        original: None,
    };
    let lacking = |lines: &[&str]| LineNote::Lacking {
        page: p1(),
        by: None,
        lines: lines.iter().map(|id| EntityUri::block(id)).collect(),
    };
    for form in 0..16 {
        let [together, went, on_page, noted] = [1, 2, 4, 8].map(|bit| form & bit != 0);
        let shown = "page block:p1\none {l}";
        let disk = if went { gone() } else { text(shown) };
        let world = world(disk, if on_page { "one\ntwo" } else { "one" });
        let record = FileRecord {
            lines: BTreeMap::from([(m.clone(), mark.clone())]),
            ..synced(shown, None)
        };
        let run = |record: &FileRecord, notes: Vec<LineNote>| {
            let mut job = world.job(lost(), Some(record));
            if together && went {
                job.given.where_is = Some(WhereIs::AllWent);
            }
            job.given.notes = notes.into();
            now(job.finish())
        };
        let end = run(
            &record,
            noted.then(|| lacking(&["l"])).into_iter().collect(),
        );
        let told = changes(&end).iter().find_map(|c| match c {
            RecordChange::Notes(notes) => Some(notes.to_vec()),
            _ => None,
        });
        let stays = together && went && on_page;
        let lines: &[&str] = if noted { &["l", "m"] } else { &["m"] };
        assert_eq!(told, stays.then(|| vec![lacking(lines)]), "{form}");
        if stays {
            let next = changes(&end).iter().find_map(|c| match c {
                RecordChange::Record(record) => Some(record.clone()),
                _ => None,
            });
            let next = next.expect("the record without the wait");
            assert!(next.lines.is_empty(), "{form}");
            assert!(changes(&run(&next, Vec::new())).is_empty(), "{form}");
        }
    }
}
