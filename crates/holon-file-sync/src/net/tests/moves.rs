//! Lines that Holon moved between two files.

use super::*;
use crate::store_port::StoredBlock;

/// Holon moved x from a.org to b.org, and the user cut it there. The write of
/// a.org asks for a take-in first. Example, not a PBT: the order of the ends is
/// the whole input.
#[test]
fn a_write_that_asks_for_a_take_in_first_sees_the_other_file_and_is_still_owed() {
    let x = LineId::parse("block:x").expect("an id");
    let b_file = FileKey::parse("b.org").expect("a path");
    let (of_a, of_b) = (shown("A block:x", 1), shown("B", 2));
    let was = StoredBlock {
        block: holon_api::block::Block::new_text(x.clone(), page(), "x"),
        place: crate::store_port::Place {
            parent: page(),
            after: None,
        },
    };
    let mark = LineMark::Waits {
        was: Some(Box::new(was)),
        left: None,
        with_file: false,
        original: None,
    };
    let record_b = FileRecord {
        file: b_file.clone(),
        page: PageId::parse("block:b").expect("an id"),
        lines: BTreeMap::from([(x.clone(), mark)]),
        ..record(&of_b)
    };
    let mut hand = Hand::start(Loaded {
        files: vec![record(&of_a), record_b],
        ..Loaded::default()
    });
    let listed = |file: &FileKey, s: &Shown| Listed {
        file: file.clone(),
        stamp: s.stamp,
        kind: ListedKind::Page,
    };
    let End::Scan(Ok(both)) = listing(&[]) else {
        unreachable!("a listing")
    };
    let both = Listing {
        files: vec![listed(&file(), &of_a), listed(&b_file, &of_b)],
        ..both
    };
    // Each look, listing and save ends, until a job runs or nothing is open.
    let settle = |hand: &mut Hand| {
        while let Some(at) = (hand.open.iter()).position(|e| !matches!(e.work, Work::Job(_))) {
            let effect = hand.open.remove(at);
            let end = match &effect.work {
                Work::Scan { .. } => End::Scan(Ok(both.clone())),
                Work::Look(file) if *file == b_file => sees_page(DiskSeen::Text(of_b.clone())),
                Work::Look(_) => sees_page(DiskSeen::Text(of_a.clone())),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
                other => panic!("not in this vault: {other:?}"),
            };
            hand.event(Event::Ended(effect.id, Ended(end)));
        }
    };
    let owed = |hand: &Hand| {
        let number = |place, of: &str, name| hand.sync.num_of(place, of, name).expect("a number");
        number(RECORD, "a.org", "taken") < number(PAGE_NOW, "block:a", "no")
    };
    settle(&mut hand);
    while hand
        .open
        .iter()
        .any(|e| matches!(e.work, Work::Job(Job::WriteOut(_))))
    {
        let write = hand.running(WRITE_OUT).subject.clone();
        let (record, text) = if write == "block:a" {
            (record(&of_a), &of_a)
        } else {
            ((*hand.sync.records[&b_file]).clone(), &of_b)
        };
        hand.end(WRITE_OUT, saves(text, record));
        settle(&mut hand);
    }
    assert!(hand.open.is_empty() && !owed(&hand), "{}", hand.table());

    hand.event(page_changed(1));
    settle(&mut hand);
    let given = (hand.open[hand.position(WRITE_OUT)].given)
        .clone()
        .expect("a job");
    let of_b = Holder::Record(b_file.clone());
    assert!(given.holders[&x].contains(&of_b), "{:?}", given.holders);
    assert!(given.records[&b_file].lines.contains_key(&x));

    let writes = hand.started(WRITE_OUT);
    let asks = FileRecord {
        being_taken_in: Some(TakenText::Known(TextHash::of(&of_a.text))),
        ..record(&of_a)
    };
    hand.end(WRITE_OUT, saves(&of_a, asks));
    settle(&mut hand);
    assert!(owed(&hand), "the write counts as done\n{}", hand.table());
    assert_eq!(hand.running(TAKE_IN).subject, "a.org");
    hand.end(TAKE_IN, saves(&of_a, record(&of_a)));
    settle(&mut hand);
    assert_eq!(hand.running(WRITE_OUT).subject, "block:a");
    assert_eq!(hand.started(WRITE_OUT), writes + 1, "{}", hand.table());
}

/// A stop came between the store change of the take-in of b.org and the save of
/// its record. Example, not a PBT: there is one such start.
#[test]
fn a_take_in_after_a_stop_gets_the_record_of_each_file_that_was_taken_in() {
    let (of_a, of_b) = (shown("A block:x", 1), shown("B", 2));
    let b_file = FileKey::parse("b.org").expect("a path");
    let record_b = FileRecord {
        file: b_file.clone(),
        page: PageId::parse("block:b").expect("an id"),
        being_taken_in: Some(TakenText::NotKnown),
        ..record(&of_b)
    };
    let hand = Hand::start(Loaded {
        files: vec![record(&of_a), record_b],
        ..Loaded::default()
    });
    let given = hand.sync.given(Some(&file()), None);
    assert!(given.records.contains_key(&b_file), "{:?}", given.records);
    let own = hand.sync.given(Some(&b_file), None);
    assert!(!own.records.contains_key(&b_file), "{:?}", own.records);
}

/// All cases, not drawn ones: what the listing says of a second file with the
/// text of a page, and whether a look read it before the listing or after it.
/// Only a file that can become a page holds the line.
#[test]
fn a_kept_copy_and_a_sync_conflict_file_hold_no_line_of_their_page() {
    let x = LineId::parse("block:x").expect("an id");
    let copy = FileKey::parse("a second.org").expect("a path");
    let of_a = shown("A block:x", 1);
    let mut wrong = Vec::new();
    for kind in [
        ListedKind::Page,
        ListedKind::KeptCopy,
        ListedKind::SyncConflict,
    ] {
        for (before, after) in [(true, false), (false, true), (true, true)] {
            let mut hand = Hand::start(Loaded {
                files: vec![record(&of_a)],
                ..Loaded::default()
            });
            let listed = |file: &FileKey, kind| Listed {
                file: file.clone(),
                stamp: of_a.stamp,
                kind,
            };
            let both = Listing {
                files: vec![listed(&file(), ListedKind::Page), listed(&copy, kind)],
                still: true,
                ..Listing::default()
            };
            let looks = Cell::new(0);
            let settle = |hand: &mut Hand, listings: bool| {
                let ends = |work: &Work| match work {
                    Work::Job(_) => false,
                    Work::Scan { .. } => listings,
                    _ => true,
                };
                while let Some(at) = hand.open.iter().position(|e| ends(&e.work)) {
                    let effect = hand.open.remove(at);
                    let end = match &effect.work {
                        Work::Scan { .. } => End::Scan(Ok(both.clone())),
                        Work::Look(file) => {
                            looks.set(looks.get() + u32::from(*file == copy));
                            sees_page(DiskSeen::Text(of_a.clone()))
                        }
                        Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                        Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
                        other => panic!("not in this vault: {other:?}"),
                    };
                    hand.event(Event::Ended(effect.id, Ended(end)));
                }
            };
            if before {
                hand.event(Event::FileTouched(copy.clone()));
                settle(&mut hand, false);
            }
            settle(&mut hand, true);
            if after {
                hand.event(Event::FileTouched(copy.clone()));
                settle(&mut hand, true);
            }
            let case = format!("{kind:?}, looks before {before}, after {after}");
            assert!(looks.get() > 0, "{case}: nobody read it\n{}", hand.table());
            let given = hand.sync.given(Some(&file()), None);
            let holds = given.holders[&x].contains(&Holder::OnDisk(copy.clone()));
            if holds != (kind == ListedKind::Page) {
                wrong.push(case);
            }
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

/// All cases, not drawn ones: what the slot has as pasted, which other record
/// names the line, and when the take-in of the slot is saved.
#[test]
fn a_slot_is_compared_when_the_last_record_loses_a_line_that_was_pasted_into_it() {
    let x = LineId::parse("block:x").expect("an id");
    let none = BTreeMap::new();
    let compare = |rows: &[Row]| {
        let of_slot = rows.iter().rev().find(|(place, _, _)| *place == SLOT);
        of_slot.map(|(_, _, c)| field(c, "compare"))
    };
    let gone = || RecordChange::Record(Arc::new(record(&shown("A", 3))));
    for pasted in [false, true] {
        for named in [false, true] {
            for unsaved in [false, true] {
                let empty = slot_row("s1", 0);
                let full = SlotRow {
                    pasted: (pasted.then(|| x.clone()).into_iter()).collect(),
                    ..empty.clone()
                };
                let other = FileRecord {
                    file: FileKey::parse("b.org").expect("a path"),
                    page: PageId::parse("block:b").expect("an id"),
                    ..record(&shown(if named { "B block:x" } else { "B" }, 2))
                };
                let mut hand = Hand::start(Loaded {
                    files: vec![record(&shown("A block:x", 1)), other],
                    slots: vec![if unsaved { empty } else { full.clone() }],
                    ..Loaded::default()
                });
                let case = format!("pasted {pasted}, named {named}, unsaved {unsaved}");
                let wanted = (pasted && !named).then(|| "1".to_string());
                if !unsaved {
                    let rows = hand.sync.apply(vec![gone()], &none);
                    assert_eq!(compare(&rows), wanted, "{case}");
                    continue;
                }
                let save = vec![RecordChange::Slot(full.clone())];
                hand.sync.pending.insert("s1".into(), save.clone().into());
                let rows = hand.sync.apply(vec![gone()], &none);
                assert_eq!(compare(&rows), None, "{case}");
                hand.sync.pending.remove("s1");
                let rows = hand.sync.apply(save.clone(), &none);
                assert_eq!(compare(&rows), Some(wanted.unwrap_or("0".into())), "{case}");
                let rows = hand.sync.apply(save, &none);
                assert_eq!(compare(&rows), Some("0".into()), "{case}: a second time");
            }
        }
    }
}

/// Two cases, not drawn ones: whose save it is.
#[test]
fn only_the_take_in_of_a_slot_ends_the_compare_that_it_owes() {
    let row = SlotRow {
        changed: Some(WallTime(1)),
        ..slot_row("s1", 0)
    };
    let back = SlotRow {
        back: BTreeSet::from([page()]),
        ..row.clone()
    };
    for (saved, owed) in [(back, "1"), (row.clone(), "0")] {
        let mut hand = Hand::start(Loaded {
            files: vec![record(&shown("A", 1))],
            slots: vec![row.clone()],
            ..Loaded::default()
        });
        let rows = hand
            .sync
            .apply(vec![RecordChange::Slot(saved)], &BTreeMap::new());
        let of_slot = rows.iter().find(|(place, _, _)| *place == SLOT);
        let (_, _, c) = of_slot.expect("the row of the slot");
        assert_eq!(field(c, "compare"), owed);
    }
}

/// A write of Holon saves the record of the file again, with the same line
/// that waits. All cases, not drawn ones: the second of the write.
#[test]
fn a_line_that_waits_keeps_its_time_when_the_record_is_saved_again() {
    const LEFT: u64 = 10;
    let on_disk = shown("A block:x", 1);
    let mark = LineMark::Waits {
        was: None,
        left: Some(Duration::from_secs(LEFT)),
        with_file: false,
        original: None,
    };
    let x = LineId::parse("block:x").expect("an id");
    let waiting = FileRecord {
        lines: BTreeMap::from([(x, mark)]),
        ..record(&on_disk)
    };
    for write in 2..LEFT - 1 {
        let mut hand = Hand::start(Loaded {
            files: vec![waiting.clone()],
            ..Loaded::default()
        });
        let end = |_: &Hand, work: &Work, _: u64| match work {
            Work::Scan { .. } => Some(listing(&[&on_disk])),
            Work::Look(_) => Some(sees_page(DiskSeen::Text(on_disk.clone()))),
            Work::Job(Job::WriteOut(_)) => Some(saves(&on_disk, waiting.clone())),
            Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
            Work::SaveStore(_) => Some(End::SaveStore(Ok(ChangeNo(1)))),
            _ => None,
        };
        goes_on(&mut hand, write, end);
        let before = hand.started(SAVE_RECORDS);
        hand.event(page_changed(1));
        goes_on(&mut hand, LEFT - 1, end);
        assert!(hand.started(SAVE_RECORDS) > before, "{}", hand.table());
        assert_eq!(hand.started(TAKE_IN), 0, "{write}\n{}", hand.table());
        goes_on(&mut hand, LEFT + 2, end);
        assert_eq!(hand.started(TAKE_IN), 1, "{write}\n{}", hand.table());
        let given = &hand.open[hand.position(TAKE_IN)].given;
        let waited = given.as_ref().expect("a job").waited;
        assert!(waited >= Duration::from_secs(LEFT), "{write}: {waited:?}");
    }
}

/// One save holds two records with the same line that waits. The record before
/// it has no line that waits, or another one whose time began at the start.
#[test]
fn two_records_in_one_save_give_a_line_that_waits_its_time_from_this_save() {
    const LEFT: u64 = 10;
    const NOW: u64 = 4;
    let on_disk = shown("A block:x", 1);
    let mark = LineMark::Waits {
        was: None,
        left: Some(Duration::from_secs(LEFT)),
        with_file: false,
        original: None,
    };
    let with_waits = |ids: &[&str]| FileRecord {
        lines: (ids.iter())
            .map(|id| (LineId::parse(id).expect("an id"), mark.clone()))
            .collect(),
        ..record(&on_disk)
    };
    for before in [&[] as &[&str], &["block:y"]] {
        let mut hand = Hand::start(Loaded {
            files: vec![with_waits(before)],
            ..Loaded::default()
        });
        goes_on(&mut hand, NOW, |_, work, _| match work {
            Work::Scan { .. } => Some(listing(&[&on_disk])),
            Work::Look(_) => Some(sees_page(DiskSeen::Text(on_disk.clone()))),
            Work::SaveRecords(_) => Some(End::SaveRecords(Ok(()))),
            Work::SaveStore(_) => Some(End::SaveStore(Ok(ChangeNo(1)))),
            _ => None,
        });
        let now = ms(hand.sync.now.awake);
        let next = RecordChange::Record(with_waits(&["block:x"]).into());
        let rows = (hand.sync).apply(vec![next.clone(), next], &BTreeMap::new());
        let last = rows.iter().rfind(|(place, _, _)| *place == RECORD);
        let (_, _, c) = last.expect("the row of the record");
        let left = num(&field(c, "waits_until")) - now;
        assert_eq!(left, ms(Duration::from_secs(LEFT)), "before: {before:?}");
    }
}

/// The record of a.org ended, and b.org has a paste of its line x. Both places
/// that can name x: the last sync, and the mark of a line that was cut.
#[test]
fn a_job_of_a_page_without_a_file_gets_the_records_with_a_paste_of_its_lines() {
    let x = LineId::parse("block:x").expect("an id");
    let b_file = FileKey::parse("b.org").expect("a path");
    let waits = BTreeMap::from([(
        x.clone(),
        LineMark::Waits {
            was: None,
            left: None,
            with_file: false,
            original: None,
        },
    )]);
    let record_b = FileRecord {
        file: b_file.clone(),
        page: PageId::parse("block:b").expect("an id"),
        lines: waits.clone(),
        ..record(&shown("B block:x", 2))
    };
    for (text, lines) in [("A block:x", BTreeMap::new()), ("A", waits)] {
        let row = NoFile {
            page: page(),
            why: WhyNoFile::GoneWithNews,
            base: record(&shown(text, 1)).base,
            base_file: record(&shown(text, 1)).file,
            lines,
            store: None,
            state: None,
        };
        let hand = Hand::start(Loaded {
            files: vec![record_b.clone()],
            no_file: vec![row.clone()],
            ..Loaded::default()
        });
        let mut given = Given {
            no_file: Some(row),
            ..hand.sync.given(None, None)
        };
        hand.sync.give_holders(None, None, &mut given);
        assert!(
            given.holders.contains_key(&x),
            "{text}: {:?}",
            given.holders
        );
        assert!(
            given.records.contains_key(&b_file),
            "{text}: {:?}",
            given.records
        );
    }
}

/// Page b lost its file, and a new one names it and no line of a.org.
#[test]
fn a_take_in_hears_of_the_new_file_of_a_page_without_one() {
    let of_b = PageId::parse("block:b").expect("an id");
    let new = Holder::OnDisk(FileKey::parse("new.org").expect("a path"));
    let mut hand = Hand::start(Loaded {
        files: vec![record(&shown("A block:x", 1))],
        no_file: vec![NoFile {
            page: of_b.clone(),
            why: WhyNoFile::GoneWithNews,
            base: record(&shown("B block:y", 2)).base,
            base_file: FileKey::parse("b.md").expect("a path"),
            lines: BTreeMap::new(),
            store: None,
            state: None,
        }],
        ..Loaded::default()
    });
    for there in [false, true] {
        if there {
            (hand.sync).names_lines(new.clone(), BTreeSet::from([of_b.clone()]));
        }
        let given = hand.sync.given(Some(&file()), None);
        let told = given.holders.get(&of_b).is_some_and(|f| f.contains(&new));
        assert_eq!(told, there, "{:?}", given.holders);
    }
}

/// The new name of a.org lacks x, and b.org has it as a paste that waits.
/// Example, not a PBT: one lookup.
#[test]
fn a_file_with_a_new_name_hears_of_the_pastes_from_its_old_one() {
    let x = LineId::parse("block:x").expect("an id");
    let new = FileKey::parse("new.org").expect("a path");
    let mark = LineMark::Waits {
        was: None,
        original: None,
        left: None,
        with_file: false,
    };
    let record_b = FileRecord {
        file: FileKey::parse("b.org").expect("a path"),
        page: PageId::parse("block:b").expect("an id"),
        lines: BTreeMap::from([(x.clone(), mark)]),
        ..record(&shown("B", 2))
    };
    let paste = Holder::Record(record_b.file.clone());
    let mut hand = Hand::start(Loaded {
        files: vec![record(&shown("A block:x", 1)), record_b],
        ..Loaded::default()
    });
    for there in [false, true] {
        if there {
            (hand.sync.names).insert(new.clone(), Names::Page(Some(page())));
        }
        let given = hand.sync.given(Some(&new), None);
        let told = given.holders.get(&x).is_some_and(|f| f.contains(&paste));
        assert_eq!(told, there, "{:?}", given.holders);
    }
}

/// The record of the page ended, and the save of its row has not. Example, not
/// a PBT: one state between two ends.
#[test]
fn a_page_whose_row_is_not_saved_yet_has_no_file_for_the_other_jobs() {
    let of_b = PageId::parse("block:b").expect("an id");
    let y = LineId::parse("block:y").expect("an id");
    let row = NoFile {
        page: of_b.clone(),
        why: WhyNoFile::Going {
            at: FileKey::parse("b.org").expect("a path"),
        },
        base: record(&shown("B block:y", 2)).base,
        base_file: FileKey::parse("b.org").expect("a path"),
        lines: BTreeMap::new(),
        store: None,
        state: None,
    };
    let mut hand = Hand::start(Loaded {
        files: vec![record(&shown("A block:x", 1))],
        ..Loaded::default()
    });
    let changes = vec![RecordChange::NoFile(row.clone())];
    (hand.sync).pending_rows(of_b.as_str(), changes.into());
    let given = hand.sync.given(Some(&file()), None);
    assert_eq!(given.without_file.get(&of_b), Some(&row));
    assert!(given.unread_pages.contains(&of_b));
    let marked = NoFile {
        lines: BTreeMap::from([(y, LineMark::Copy)]),
        ..row
    };
    hand.sync.forgot(Vec::new(), vec![marked.clone()]);
    let given = hand.sync.given(Some(&file()), None);
    assert_eq!(given.without_file.get(&of_b), Some(&marked));
}

/// The page a waits for the path of b.org, and its file still shows a line that
/// Holon moved to the page b. Example, not a PBT: the order of the ends is the
/// whole input.
#[test]
fn a_write_beside_a_taken_path_is_owed_again_when_the_other_file_has_the_line() {
    let b_file = FileKey::parse("b.org").expect("a path");
    let b_page = PageId::parse("block:b").expect("an id");
    let (of_a, old_b, new_b) = (shown("A x", 1), shown("B", 2), shown("B x", 3));
    let record_b = |of_b: &Shown| FileRecord {
        file: b_file.clone(),
        page: b_page.clone(),
        ..record(of_b)
    };
    let record_a = |of_b: &Shown| FileRecord {
        refusal: Some(crate::record::Refusal {
            cause: crate::record::Cause::PathTaken { by: b_page.clone() },
            saw: None,
            names: BTreeSet::new(),
            page: None,
        }),
        waits: vec![
            crate::record::Wait {
                row: Holder::Page(b_page.clone()),
                held: record_b(of_b).synced().into(),
            },
            crate::record::Wait {
                row: Holder::FreePath(b_file.clone()),
                held: crate::record::Held::Nothing,
            },
        ],
        ..record(&of_a)
    };
    let mut hand = Hand::start(Loaded {
        files: vec![record(&of_a), record_b(&old_b)],
        ..Loaded::default()
    });
    // Each effect ends, until nothing is open; the subjects of the writes.
    let settle = |hand: &mut Hand, of_b: &Shown| {
        let mut writes = Vec::new();
        while !hand.open.is_empty() {
            assert!(writes.len() < 9, "no rest\n{}", hand.table());
            let effect = hand.open.remove(0);
            let end = match &effect.work {
                Work::Scan { .. } => {
                    let End::Scan(Ok(none)) = listing(&[]) else {
                        unreachable!("a listing")
                    };
                    let files = [(file(), &of_a), (b_file.clone(), of_b)];
                    let files = files.map(|(file, s)| Listed {
                        file,
                        stamp: s.stamp,
                        kind: ListedKind::Page,
                    });
                    End::Scan(Ok(Listing {
                        files: files.into(),
                        ..none
                    }))
                }
                Work::Look(file) if *file == b_file => sees_page(DiskSeen::Text(of_b.clone())),
                Work::Look(_) => sees_page(DiskSeen::Text(of_a.clone())),
                Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
                Work::Job(Job::WriteOut(page)) => {
                    writes.push(page.clone());
                    if *page == b_page {
                        saves(of_b, record_b(of_b))
                    } else {
                        let b = hand.sync.records[&b_file].clone();
                        let known = b.synced() == record_b(&new_b).synced();
                        saves(&of_a, record_a(if known { &new_b } else { &old_b }))
                    }
                }
                other => panic!("not in this vault: {other:?}"),
            };
            hand.event(Event::Ended(effect.id, Ended(end)));
        }
        writes
    };
    settle(&mut hand, &old_b);
    hand.event(Event::StoreChanged {
        doc: StoreDoc::Global,
        no: ChangeNo(1),
        pages: vec![b_page.clone()],
        from_device: false,
    });
    let writes = settle(&mut hand, &new_b);
    assert_eq!(writes, [b_page.clone(), page()], "{}", hand.table());
    assert!(hand.sync.at_rest(), "{:?}", hand.sync.not_at_rest());
}

/// The title of a.org asks for the path of b.org. A person touches a.org before
/// the save of that refusal ends: the next look says if it is still true.
// Example, not a PBT: the order of the ends is the whole input.
#[test]
fn a_taken_path_is_told_after_the_look_that_runs_and_only_when_it_stays_true() {
    let b_page = PageId::parse("block:b").expect("an id");
    let of_a = shown("A", 1);
    let refused = FileRecord {
        refusal: Some(crate::record::Refusal {
            cause: crate::record::Cause::PathTaken { by: b_page.clone() },
            saw: None,
            names: BTreeSet::new(),
            page: None,
        }),
        ..record(&of_a)
    };
    // The page of the file at the look that follows. `None`: nobody touched it.
    for looked in [None, Some(page()), Some(b_page.clone())] {
        let mut hand = Hand::start(Loaded {
            files: vec![record(&of_a)],
            ..Loaded::default()
        });
        let look = |of: &PageId| End::Look {
            disk: DiskSeen::Text(of_a.clone()),
            names: Some(Names::Page(Some(of.clone()))),
        };
        // Each call ends, and with `jobs` each job too.
        let settle = |hand: &mut Hand, jobs: bool| {
            let ends = |e: &Effect| jobs || !matches!(e.work, Work::Job(_));
            while let Some(at) = hand.open.iter().position(ends) {
                let effect = hand.open.remove(at);
                let end = match &effect.work {
                    Work::Scan { .. } => listing(&[&of_a]),
                    Work::Look(_) => look(&page()),
                    Work::SaveRecords(_) => End::SaveRecords(Ok(())),
                    Work::SaveStore(_) => End::SaveStore(Ok(ChangeNo(1))),
                    Work::Job(Job::WriteOut(_)) => saves(&of_a, record(&of_a)),
                    other => panic!("not in this vault: {other:?}"),
                };
                hand.event(Event::Ended(effect.id, Ended(end)));
            }
        };
        let told = |hand: &Hand| {
            let notices = hand.sync.notices().into_iter();
            notices
                .filter(|n| matches!(n.what, What::Refused(_)))
                .count()
        };
        settle(&mut hand, true);
        hand.event(page_changed(1));
        settle(&mut hand, false);
        hand.end(WRITE_OUT, saves(&of_a, refused.clone()));
        if looked.is_some() {
            hand.event(Event::FileTouched(file()));
        }
        hand.end(SAVE_RECORDS, End::SaveRecords(Ok(())));
        assert!(hand.sync.records[&file()].refusal.is_some(), "{looked:?}");
        assert_eq!(
            told(&hand),
            usize::from(looked.is_none()),
            "{looked:?}\n{}",
            hand.table()
        );

        if let Some(now) = &looked {
            hand.end(LOOK, look(now));
        }
        let stays = usize::from(looked != Some(b_page.clone()));
        assert_eq!(told(&hand), stays, "{looked:?}\n{}", hand.table());
        if stays == 1 {
            // A notice that stands does not go for a look.
            hand.event(Event::FileTouched(file()));
            assert_eq!(told(&hand), 1, "{looked:?}\n{}", hand.table());
        }
    }
}
