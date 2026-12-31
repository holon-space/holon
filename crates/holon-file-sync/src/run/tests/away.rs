//! Lines of a file that live on another page, and a page that is a line now.
//!
//! The lists of cases are closed and short, so each test runs all of them in
//! place of drawn ones.

mod joined;

use super::*;
use crate::record::LineMark;
use crate::record::Refusal;
use crate::record::Row;
use crate::record::Wait;
use crate::store_port::Expect;
use crate::store_port::WantedLine;

/// A [`World`] whose store has more than one page, each as the text of a file.
struct Pages {
    world: World,
    store: Vec<&'static str>,
    /// The notes before the job.
    notes: Vec<LineNote>,
}

fn q() -> PageId {
    EntityUri::block("q")
}

fn q_file() -> FileKey {
    FileKey::parse("q.org").expect("a path")
}

fn lines_of(text: &str) -> Vec<StoredBlock> {
    MarkedLines.parse(&file(), text).expect("a page").blocks
}

#[async_trait]
impl StorePort for Pages {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let pages: Vec<Vec<StoredBlock>> = self.store.iter().map(|t| lines_of(t)).collect();
        let page = |id: &PageId| pages.iter().find(|blocks| blocks[0].block.id == *id);
        let line = |WantedLine { line: id, in_base }: &WantedLine| {
            let on = pages.iter().find(|b| b.iter().any(|b| b.block.id == *id));
            let Some(blocks) = on else {
                return if *in_base {
                    LineNow::Deleted
                } else {
                    LineNow::NotHeld
                };
            };
            let found = blocks.iter().find(|b| b.block.id == *id).expect("found");
            let (page, block) = (blocks[0].block.id.clone(), Box::new(found.clone()));
            if wants.pages.contains(&page) {
                LineNow::Here(block)
            } else {
                LineNow::Elsewhere { page, block }
            }
        };
        let changes = *self.world.changes.lock().expect("no panic");
        Ok(StoreView {
            pages: (wants.pages.iter())
                .map(|id| match page(id) {
                    Some(blocks) => PageView::Loaded {
                        doc: StoreDoc::Global,
                        mount: None,
                        above: Vec::new(),
                        blocks: blocks.clone(),
                        below: Vec::new(),
                    },
                    None => PageView::Absent,
                })
                .collect(),
            lines: (wants.lines.iter())
                .map(|l| (l.line.clone(), line(l)))
                .collect(),
            version: StoreVersion(changes.to_string()),
            holds: vec![(StoreDoc::Global, ChangeNo(changes))],
            has_shares: false,
            older_than_known: self.world.older,
        })
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        self.world.apply(change).await
    }

    async fn apply_decided(
        &self,
        _: &Wants,
        _: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        unimplemented!()
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        StorePort::save(&self.world, doc).await
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        unimplemented!()
    }
}

/// The file of the page q: its last sync, its text now, and the marked line.
#[derive(Debug, Clone)]
struct Other {
    base: &'static str,
    now: DiskSeen,
    waits: Option<&'static str>,
}

/// The line was in the file at its last sync, and the user cut it there.
fn cut(id: &str, base: &str) -> LineMark {
    let was = lines_of(base)
        .into_iter()
        .find(|b| b.block.id == EntityUri::block(id));
    LineMark::Waits {
        was: Some(Box::new(was.expect("a line of the last sync"))),
        left: None,
        with_file: false,
        original: None,
    }
}

fn waiting() -> LineMark {
    LineMark::Waits {
        was: None,
        left: Some(Duration::from_secs(30)),
        with_file: false,
        original: None,
    }
}

impl Pages {
    fn new(disk: DiskSeen, store: &[&'static str]) -> Self {
        Self {
            world: World {
                format: &MarkedLines,
                lands: Some(0),
                alone: true,
                ..World::new(disk, &[])
            },
            store: store.to_vec(),
            notes: Vec::new(),
        }
    }

    /// After a removal a listing proves that no other file has the page, and
    /// the next write ends the record.
    fn run(&self, job: Job, record: &FileRecord, other: Option<&Other>) -> JobEnd {
        let end = self.run_beside(job, record, (q_file(), q()), other);
        let opened = end.opened.as_ref().filter(|r| {
            let change = r.open_write.as_ref().map(|open| &open.change);
            matches!(change, Some(FileChange::Remove { .. })) && self.text().is_none()
        });
        let Some(opened) = opened else {
            return end;
        };
        assert_eq!(end.after.as_ref().expect("no failure").changes, []);
        let proven = self.run_beside(Job::WriteOut(p1()), opened, (q_file(), q()), other);
        JobEnd {
            after: proven.after,
            ..end
        }
    }

    fn run_beside(
        &self,
        job: Job,
        record: &FileRecord,
        (file, page): (FileKey, PageId),
        other: Option<&Other>,
    ) -> JobEnd {
        let other = other.map(|other| Self::other_beside((file, page), other));
        self.run_with(job, record, other)
    }

    /// The file of `page` as [`Pages::run_in`] takes it.
    fn other_beside(
        (file, page): (FileKey, PageId),
        other: &Other,
    ) -> (FileKey, &DiskSeen, Option<FileRecord>, BTreeSet<LineId>) {
        let marks = other.waits.map(|id| (EntityUri::block(id), waiting()));
        let record = FileRecord {
            file: file.clone(),
            page,
            lines: marks.into_iter().collect(),
            ..synced(other.base, None)
        };
        let mut named = MarkedLines.ids_in(other.base);
        named.extend((shown_text(&other.now).iter()).flat_map(|s| MarkedLines.ids_in(&s.text)));
        (file, &other.now, Some(record), named)
    }

    /// The other file with its record and the lines that the two name.
    fn run_with(
        &self,
        job: Job,
        record: &FileRecord,
        other: Option<(FileKey, &DiskSeen, Option<FileRecord>, BTreeSet<LineId>)>,
    ) -> JobEnd {
        self.run_in(self, job, record, other)
    }

    fn run_in(
        &self,
        store: &dyn StorePort,
        job: Job,
        record: &FileRecord,
        other: Option<(FileKey, &DiskSeen, Option<FileRecord>, BTreeSet<LineId>)>,
    ) -> JobEnd {
        let mut run = self.world.job(job, Some(record));
        run.ports.store = store;
        run.given.notes = self.notes.clone().into();
        if let Some((file, now, record, named)) = other {
            let mut files = self.world.other_files.lock().expect("no panic");
            files.insert(file.clone(), now.clone());
            let of_record = record.iter().map(|_| Row::Record(file.clone()));
            let rows = BTreeSet::from_iter(of_record.chain([Row::OnDisk(file.clone())]));
            // The net knows no line of a slot text that no job read.
            let known = (run.given.slot.as_ref()).map(|slot| match &slot.old {
                Base::Known { text, .. } => MarkedLines.ids_in(text),
                Base::None | Base::NotKnown(_) => BTreeSet::new(),
            });
            let named = named
                .into_iter()
                .filter(|id| known.as_ref().is_none_or(|k| k.contains(id)));
            run.given.holders = Arc::new(named.map(|id| (id, rows.clone())).collect());
            run.given.homes.lock().expect("no panic").extend(
                (record.iter()).map(|record| (record.page.clone(), Arc::new(record.clone()))),
            );
            let records = record
                .into_iter()
                .map(|record| (file.clone(), Arc::new(record)));
            run.given.records = Arc::new(records.collect());
        }
        now(run.finish())
    }

    /// Holon stopped with the write open, before and after the change of the
    /// file, and decides again: the end is the one without a stop.
    fn write_ends_the_same_after_a_stop(
        &self,
        before: &DiskSeen,
        end: &JobEnd,
        other: Option<&Other>,
        case: &str,
    ) {
        let Some(opened) = &end.opened else {
            assert_eq!(
                *before,
                *self.world.disk.lock().expect("no panic"),
                "{case}"
            );
            return;
        };
        let after = self.world.disk.lock().expect("no panic").clone();
        for disk in [before.clone(), after] {
            let again = Pages::new(disk, &self.store);
            let second = again.run(Job::WriteOut(p1()), opened, other);
            assert_eq!(again.text(), self.text(), "{case}");
            assert_eq!(saved(&second), saved(end), "{case}");
        }
    }

    fn text(&self) -> Option<String> {
        shown_text(&self.world.disk.lock().expect("no panic")).map(|s| s.text.to_string())
    }
}

/// The file of q, and whether it has the lines `l` for sure.
fn others(with: &'static str, without: &'static str) -> Vec<(Option<Other>, bool)> {
    let other = |base, now, waits| Some(Other { base, now, waits });
    vec![
        (None, false),
        (other(without, text(without), None), false),
        (other(without, text(with), None), false),
        (other(with, text(without), None), false),
        (other(with, text(with), Some("l")), false),
        (
            other(with, DiskSeen::Unreadable(Reason("in use".into())), None),
            false,
        ),
        (other(with, DiskSeen::FolderNotPresent, None), false),
        (other(with, gone(), None), false),
        (other(with, text(with), None), true),
    ]
}

type Saved = (Option<Arc<str>>, BTreeMap<LineId, LineMark>, Vec<Wait>);

/// The new record without what the write itself brings. `None`: it ended.
fn saved(end: &JobEnd) -> Option<Saved> {
    let changes = &end.after.as_ref().expect("no failure").changes;
    if matches!(&changes[..], [RecordChange::End { .. }]) {
        return None;
    }
    let new = new_record(end);
    let base = match new.base {
        Base::Known { text, .. } => Some(text),
        _ => None,
    };
    Some((base, new.lines, new.waits))
}

fn waits_for_q(record: &FileRecord) -> bool {
    record.waits.iter().any(|w| w.row == Row::Page(q()))
}

fn ids(text: &str) -> BTreeSet<LineId> {
    lines_of(text).into_iter().map(|b| b.block.id).collect()
}

const BASE: &str = "page block:p1\none {l}\n>below {n}\ntwo {m}";

#[test]
fn a_line_that_holon_moved_leaves_its_file_only_when_the_other_file_has_it() {
    let with = "page block:q\none {l}\n>below {n}";
    let mut others = others(with, "page block:q\n");
    let without_child = Other {
        base: with,
        now: text("page block:q\none {l}"),
        waits: None,
    };
    others.push((Some(without_child.clone()), true));
    for (other, arrived) in others {
        for pasted in [false, true] {
            let case = format!("{other:?} {pasted}");
            let pages = Pages::new(text(BASE), &["page block:p1\ntwo {m}", with]);
            let mut record = synced(BASE, None);
            if pasted {
                record.lines.insert(EntityUri::block("l"), waiting());
            }
            let end = pages.run(Job::WriteOut(p1()), &record, other.as_ref());
            let new = new_record(&end);
            let left = ids(&pages.text().expect("a file"));
            // The child has no mark of its own.
            let child_leaves = other
                .as_ref()
                .is_some_and(|o| o.waits.is_some() || arrived && o.now != without_child.now);
            let goes = arrived && !pasted;
            assert_eq!(left.contains(&EntityUri::block("l")), !goes, "{case}");
            assert_eq!(
                left.contains(&EntityUri::block("n")),
                !child_leaves,
                "{case}"
            );
            assert!(left.contains(&EntityUri::block("m")), "{case}");
            assert_eq!(waits_for_q(&new), !(goes && child_leaves), "{case}");
            assert_eq!(
                new.lines.contains_key(&EntityUri::block("l")),
                pasted,
                "{case}"
            );
            assert!(end.kept.is_empty(), "{case}");
            pages.write_ends_the_same_after_a_stop(&text(BASE), &end, other.as_ref(), &case);
        }
    }
}

/// How a line of the record is marked, whether the file shows it, and where it
/// lives: no take-in has decided yet about a marked line that the file shows.
#[test]
fn a_write_keeps_to_the_marks_of_the_record() {
    let l = EntityUri::block("l");
    let mut was = lines_of("page block:p1\none {l}").remove(1);
    (was.block.created_at, was.block.updated_at) = (0, 0);
    let marks = [
        None,
        Some(LineMark::Copy),
        Some(waiting()),
        Some(LineMark::Waits {
            was: Some(Box::new(was)),
            left: None,
            with_file: false,
            original: None,
        }),
    ];
    let q_text = "page block:q\none {l}";
    let of_q = Other {
        base: q_text,
        now: text(q_text),
        waits: None,
    };
    for mark in &marks {
        for shown in [false, true] {
            for (here, there) in [(true, false), (false, true), (false, false)] {
                for edited in [false, true] {
                    let case = format!("{mark:?} shown {shown} here {here} there {there} {edited}");
                    let base = if shown {
                        "page block:p1\none {l}\ntwo {m}"
                    } else {
                        "page block:p1\ntwo {m}"
                    };
                    let page = match (here, edited) {
                        (true, true) => "page block:p1\none {l}\nnew {m}",
                        (true, false) => "page block:p1\none {l}\ntwo {m}",
                        (false, true) => "page block:p1\nnew {m}",
                        (false, false) => "page block:p1\ntwo {m}",
                    };
                    let q_page = if there { q_text } else { "page block:q\n" };
                    let pages = Pages::new(text(base), &[page, q_page]);
                    let mut record = synced(base, None);
                    record.lines.extend(mark.clone().map(|m| (l.clone(), m)));
                    let end = pages.run(Job::WriteOut(p1()), &record, Some(&of_q));
                    if mark.is_some() && shown && !there {
                        assert_eq!(pages.text().as_deref(), Some(base), "{case}");
                        assert_eq!(end.after.expect("no failure").changes, [], "{case}");
                        continue;
                    }
                    let held_back = matches!(mark, Some(LineMark::Waits { was: Some(_), .. }));
                    let in_file = match (here, there) {
                        (true, _) => shown || !held_back,
                        (_, true) => shown && mark.is_some(),
                        _ => false,
                    };
                    let text_now = pages.text().expect("a file");
                    assert_eq!(text_now.contains("{l}"), in_file, "{case}");
                    assert_eq!(text_now.contains("new {m}"), edited, "{case}");
                    let new = new_record(&end);
                    let kept = mark
                        .as_ref()
                        .filter(|m| **m != LineMark::Copy && (in_file || here));
                    assert_eq!(new.lines.get(&l), kept, "{case}");
                    assert_eq!(waits_for_q(&new), there && in_file, "{case}");
                    pages.write_ends_the_same_after_a_stop(&text(base), &end, Some(&of_q), &case);
                }
            }
        }
    }
}

/// The page p1 is a line of the page q.
const LINE: &str = "page block:q\nother {z}\na {p1}\n>one {l}\n>>below {n}\n>two {m}";

#[test]
fn the_old_file_of_a_line_goes_only_when_the_other_file_has_each_of_its_lines() {
    for (other, arrived) in others(LINE, "page block:q\nother {z}") {
        for (disk, unread) in [
            (text(BASE), false),
            (text("page block:p1\nnew {l}\n>below {n}\ntwo {m}"), true),
            (gone(), false),
        ] {
            let case = format!("{other:?} {disk:?}");
            let is_gone = disk == gone();
            let pages = Pages::new(disk.clone(), &[LINE]);
            let end = pages.run(Job::WriteOut(p1()), &synced(BASE, None), other.as_ref());
            let changes = &end.after.as_ref().expect("no failure").changes;
            let ends = matches!(&changes[..], [RecordChange::End { .. }]);
            assert_eq!(ends, is_gone || arrived && !unread, "{case}: {changes:?}");
            assert_eq!(pages.text().is_none(), ends, "{case}");
            if !ends && !unread {
                assert!(waits_for_q(&new_record(&end)), "{case}");
                // The same facts save nothing a second time.
                let again = pages.run(Job::WriteOut(p1()), &new_record(&end), other.as_ref());
                assert_eq!(again.after.expect("no failure").changes, [], "{case}");
            }
            assert!(
                pages.world.applied.lock().expect("no panic").is_empty(),
                "{case}"
            );
            pages.write_ends_the_same_after_a_stop(&disk, &end, other.as_ref(), &case);
        }
    }
}

/// "Holon removes a.outline only when it is exactly the file that it knows"
/// (LEFTOVERSTANDS1987). Fixed cases: nobody saves beside the removal, a
/// program saves the old file with the same text, or takes the line out of the
/// other one.
#[test]
fn a_file_that_is_saved_beside_the_removal_of_the_old_file_keeps_it() {
    let DiskSeen::Text(mut again) = text(BASE) else {
        unreachable!("it is a text")
    };
    again.stamp.modified_ns += 1;
    let without_line = text("page block:q\nother {z}");
    for (saved, stays) in [
        (None, false),
        (Some((None, DiskSeen::Text(again))), true),
        (Some((Some(q_file()), without_line)), true),
    ] {
        let case = format!("{saved:?}");
        let pages = Pages::new(text(BASE), &[LINE]);
        *pages.world.saved_beside_removal.lock().expect("no panic") = saved;
        let other = Other {
            base: LINE,
            now: text(LINE),
            waits: None,
        };
        let end = pages.run(Job::WriteOut(p1()), &synced(BASE, None), Some(&other));
        assert_eq!(pages.text().as_deref(), stays.then_some(BASE), "{case}");
        assert_eq!(end.failed, None, "{case}");
        assert_eq!(end.found_no_file, stays, "it is tried again: {case}");
        if stays {
            assert_eq!(new_record(&end).open_write, None, "{case}");
        }
    }
}

/// "A fixed case must show" the stop between the removal and the write-back of
/// a.outline (LEFTOVERSTANDS1987).
// Example, not a PBT: what the slot holds times the file of the line is the input.
#[test]
fn a_stop_after_the_removal_of_the_old_file_puts_it_back_when_it_is_owed() {
    let DiskSeen::Text(known) = text(BASE) else {
        unreachable!("it is a text")
    };
    let mut newer = known.stamp;
    newer.modified_ns += 1;
    let without_line = "page block:q\nother {z}";
    let typed = "page block:p1\nnew {l}\n>below {n}\ntwo {m}";
    for (in_slot, came_off, line, back) in [
        (SlotSeen::Stamp(known.stamp), BASE, LINE, false),
        (SlotSeen::Stamp(newer), BASE, LINE, true),
        // The take-in of the slot brings the typed word.
        (SlotSeen::Stamp(newer), typed, LINE, false),
        (SlotSeen::Stamp(newer), typed, without_line, true),
        (SlotSeen::Stamp(newer), BASE, without_line, true),
        (SlotSeen::Stamp(known.stamp), BASE, without_line, true),
        // A person took the file away before the removal.
        (SlotSeen::Empty, BASE, without_line, false),
    ] {
        let case = format!("{in_slot:?} {came_off:?} {line:?}");
        let mut pages = Pages::new(gone(), &[LINE]);
        pages.world.in_slot = in_slot;
        pages.world.came_off = Some(came_off);
        let record = FileRecord {
            open_write: Some(OpenWrite {
                change: FileChange::Remove {
                    path: file(),
                    expect: known.clone(),
                },
                lines: BTreeSet::new(),
                slot: SlotName("slot".into()),
            }),
            ..synced(BASE, None)
        };
        let other = Other {
            base: LINE,
            now: text(line),
            waits: None,
        };
        pages.run_beside(Job::WriteOut(p1()), &record, (q_file(), q()), Some(&other));
        assert_eq!(pages.text().as_deref(), back.then_some(BASE), "{case}");
    }
}

/// SLOTISAFILE1987: "first back to its path if the path is free". A second stop
/// came after the save of the row, before the file was back.
// Example, not a PBT: one state of the record is the input.
#[test]
fn a_stop_before_the_old_file_was_back_puts_it_back_at_the_next_start() {
    let pages = Pages::new(gone(), &[LINE]);
    let record = FileRecord {
        open_write: Some(OpenWrite {
            change: FileChange::New {
                path: file(),
                text: BASE.into(),
            },
            lines: BTreeSet::new(),
            slot: SlotName("slot".into()),
        }),
        ..synced(BASE, None)
    };
    let other = Other {
        base: LINE,
        now: text(LINE),
        waits: None,
    };
    pages.run_beside(Job::WriteOut(p1()), &record, (q_file(), q()), Some(&other));
    assert_eq!(pages.text().as_deref(), Some(BASE));
}

#[test]
fn an_older_store_that_says_line_takes_no_text_away() {
    for older in [false, true] {
        let mut pages = Pages::new(text(BASE), &[LINE]);
        pages.world.older = older;
        let newer = Other {
            base: LINE,
            now: text(LINE),
            waits: None,
        };
        pages.run(Job::WriteOut(p1()), &synced(BASE, None), Some(&newer));
        assert_eq!(pages.text().is_some(), older);
        let mut pages = Pages::new(gone(), &[LINE]);
        pages.world.older = older;
        let end = pages.run(Job::PageLost(p1()), &synced(BASE, None), None);
        let changes = &end.after.as_ref().expect("no failure").changes;
        assert!(
            matches!(&changes[..], [RecordChange::End { .. }]),
            "{changes:?}"
        );
        assert_eq!(end.kept.len(), usize::from(older));
        assert!(pages.world.applied.lock().expect("no panic").is_empty());
    }
}

#[test]
fn a_save_into_the_old_file_of_a_line_goes_to_the_line() {
    for (saved, wished) in [
        (BASE, vec![]),
        ("page block:p1\nnew {l}\n>below {n}\ntwo {m}", vec!["set l"]),
        (
            "page block:p1\none {l}\n>below {n}\ntwo {m}\nmine {x}",
            vec!["create x below p1"],
        ),
        ("page block:p1\none {l}\n>below {n}", vec!["delete m"]),
        (
            "page block:p1\none {l}\ntwo {m}\n>below {n}",
            vec!["move n below m"],
        ),
    ] {
        let pages = Pages::new(text(saved), &[LINE]);
        let end = pages.run(Job::TakeIn(file()), &synced(BASE, None), None);
        let applied = pages.world.applied.lock().expect("no panic");
        let writes: Vec<String> = (applied.iter().flat_map(|c| &c.writes))
            .map(|w| match w {
                BlockWrite::SetField { block, .. } => format!("set {}", block.id()),
                BlockWrite::Create { block, .. } => {
                    format!(
                        "create {} below {}",
                        block.block.id.id(),
                        block.place.parent.id()
                    )
                }
                BlockWrite::Move { block, place } => {
                    format!("move {} below {}", block.id(), place.parent.id())
                }
                BlockWrite::Delete(block) => format!("delete {}", block.id()),
            })
            .collect();
        assert_eq!(writes, wished, "{saved:?}");
        assert!(end.kept.is_empty(), "{saved:?}");
        let changes = &end.after.as_ref().expect("no failure").changes;
        assert!(
            !changes.iter().any(|c| matches!(c, RecordChange::Notes(_))),
            "{saved:?}: {changes:?}"
        );
        let new = new_record(&end);
        assert_eq!(new.page, p1(), "{saved:?}");
        assert!(
            matches!(&new.base, Base::Known { text, .. } if **text == *saved),
            "{saved:?}"
        );
    }
}

/// An old copy deletes no line: what the file of the page of the line shows, or
/// had when nobody can read it, stays with one note.
#[test]
fn a_line_deleted_in_the_old_file_of_a_line_goes_only_when_the_newer_file_lacks_it() {
    let without = "page block:q\nother {z}";
    let only_n = "page block:q\nother {z}\na {p1}\n>below {n}";
    let unread = DiskSeen::Unreadable(Reason("in use".into()));
    let mut newer = vec![(None, without)];
    for (base, now, has) in [
        (without, text(without), without),
        (without, text(LINE), LINE),
        (LINE, text(LINE), LINE),
        (LINE, text(without), without),
        (LINE, text(only_n), only_n),
        (LINE, unread.clone(), LINE),
        (LINE, DiskSeen::FolderNotPresent, LINE),
        (without, unread, without),
        // It can have a new name, and then it still has the line.
        (LINE, gone(), LINE),
    ] {
        newer.push((
            Some(Other {
                base,
                now,
                waits: None,
            }),
            has,
        ));
    }
    for (other, has) in &newer {
        for (saved, deleted) in [
            ("page block:p1\none {l}\n>below {n}", &["m"][..]),
            ("page block:p1\none {l}\ntwo {m}", &["n"]),
            ("page block:p1\ntwo {m}", &["l", "n"]),
        ] {
            let case = format!("{other:?} {saved:?}");
            let shows = |id: &str| has.contains(&format!("{{{id}}}"));
            let stays: Vec<&str> = (deleted.iter().copied())
                .filter(|id| shows(id) || *id == "l" && shows("n"))
                .collect();
            let pages = Pages::new(text(saved), &[LINE]);
            let end = pages.run(Job::TakeIn(file()), &synced(BASE, None), other.as_ref());
            let applied = pages.world.applied.lock().expect("no panic");
            let went: BTreeSet<LineId> = (applied.iter().flat_map(|c| &c.expects))
                .filter_map(|(_, e)| match e {
                    Expect::Subtree { blocks, .. } => Some(blocks),
                    _ => None,
                })
                .flatten()
                .map(|b| b.block.id.clone())
                .collect();
            let goes: BTreeSet<LineId> = (deleted.iter())
                .filter(|id| !stays.contains(id))
                .map(|id| EntityUri::block(id))
                .collect();
            assert_eq!(went, goes, "{case}");
            if other
                .as_ref()
                .is_some_and(|o| matches!(o.now, DiskSeen::Gone(_)))
            {
                // The end of its record decides, so there is nothing to tell
                // yet.
                assert_eq!(put_back(&end), [""; 0], "{case}");
                continue;
            }
            assert_eq!(put_back(&end), stays, "{case}");
            if goes.is_empty() {
                let changes = &end.after.as_ref().expect("no failure").changes;
                let new = changes.iter().find_map(|c| match c {
                    RecordChange::Record(new) => Some(new),
                    _ => None,
                });
                let new = new.expect("the text is taken in");
                let again = pages.run(Job::TakeIn(file()), new, other.as_ref());
                assert_eq!(put_back(&again), [""; 0], "{case}");
            }
        }
    }
}

fn told(end: &JobEnd) -> Vec<LineNote> {
    (end.after.as_ref().expect("no failure").changes.iter())
        .filter_map(|c| match c {
            RecordChange::Notes(notes) => Some(notes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn put_back(end: &JobEnd) -> Vec<String> {
    (told(end).iter())
        .map(|note| match note {
            LineNote::PutBack { line, .. } => line.id().to_string(),
            other => panic!("no note {other:?}"),
        })
        .collect()
}

/// Each line of the file is on the page, or on q with or without its place in
/// the file of q. All 729 cases.
#[test]
fn the_lines_that_stay_keep_their_order_and_the_nearest_line_above_them() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Now {
        Here,
        Stays,
        Leaves,
    }
    const LINES: [(&str, Option<usize>); 6] = [
        ("a", None),
        ("b", Some(0)),
        ("c", Some(1)),
        ("d", Some(0)),
        ("e", None),
        ("f", None),
    ];
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    // The lines that stand, each below the nearest one above it.
    let page = |name: &str, stands: &dyn Fn(usize) -> bool| {
        let depth = |at: usize| {
            std::iter::successors(LINES[at].1, |up| LINES[*up].1)
                .filter(|up| stands(*up))
                .count()
        };
        let lines = (0..6).filter(|at| stands(*at)).map(|at| {
            let (id, _) = LINES[at];
            format!("{}{id} {{{id}}}", ">".repeat(depth(at)))
        });
        leak(format!(
            "page block:{name}\n{}",
            lines.collect::<Vec<_>>().join("\n")
        ))
    };
    let base = page("p1", &|_| true);
    for case in 0..3_usize.pow(6) {
        let now =
            |at: usize| [Now::Here, Now::Stays, Now::Leaves][case / 3_usize.pow(at as u32) % 3];
        let case = format!("{:?}", (0..6).map(now).collect::<Vec<_>>());
        let on_q = page("q", &|at| now(at) != Now::Here);
        let in_q_file = page("q", &|at| now(at) == Now::Leaves);
        let pages = Pages::new(text(base), &[page("p1", &|at| now(at) == Now::Here), on_q]);
        let other = Other {
            base: in_q_file,
            now: text(in_q_file),
            waits: None,
        };
        pages.run(Job::WriteOut(p1()), &synced(base, None), Some(&other));
        let written = lines_of(&pages.text().expect("a file"));
        let stands: Vec<usize> = (written[1..].iter())
            .map(|b| {
                (LINES
                    .iter()
                    .position(|(id, _)| b.block.id == EntityUri::block(id)))
                .expect("a line of the case")
            })
            .collect();
        let wished: BTreeSet<usize> = (0..6).filter(|at| now(*at) != Now::Leaves).collect();
        assert_eq!(stands.len(), wished.len(), "{case}");
        assert_eq!(
            stands.iter().copied().collect::<BTreeSet<_>>(),
            wished,
            "{case}"
        );
        let mut last: BTreeMap<&LineId, usize> = BTreeMap::new();
        for (b, at) in written[1..].iter().zip(stands) {
            let above = std::iter::successors(LINES[at].1, |up| LINES[*up].1)
                .find(|up| now(*up) == Now::Here || now(at) == Now::Stays && now(*up) == Now::Stays)
                .map_or_else(p1, |up| EntityUri::block(LINES[up].0));
            assert_eq!(b.place.parent, above, "{case}");
            let before = last.insert(&b.place.parent, at);
            assert!(
                before.is_none_or(|before| before < at),
                "{case}: {written:?}"
            );
        }
    }
}

/// Holon stopped before the save of a record that only gets its waits.
#[test]
fn a_file_that_waited_is_written_alike_with_and_without_its_saved_wait() {
    const ON_Q: &str = "page block:q\none {l}\n>below {n}";
    for (store, with) in [
        (vec!["page block:p1\ntwo {m}", ON_Q], ON_Q),
        (vec![LINE], LINE),
    ] {
        let mut waited = 0;
        for (other, _) in others(with, "page block:q\n") {
            let case = format!("{store:?} {other:?}");
            let record = synced(BASE, None);
            let pages = Pages::new(text(BASE), &store);
            let first = pages.run(Job::WriteOut(p1()), &record, other.as_ref());
            if pages.text().as_deref() != Some(BASE) {
                continue;
            }
            waited += 1;
            let saved_wait = new_record(&first);
            assert!(waits_for_q(&saved_wait), "{case}");
            let arrived = Other {
                base: with,
                now: text(with),
                waits: None,
            };
            let [without, with_it] = [record, saved_wait].map(|record| {
                let pages = Pages::new(text(BASE), &store);
                let end = pages.run(Job::WriteOut(p1()), &record, Some(&arrived));
                (pages.text(), saved(&end))
            });
            assert_eq!(without, with_it, "{case}");
            let (now, record) = with_it;
            assert!(
                now.is_none_or(|text| ids(&text) == ids("page block:p1\ntwo {m}")),
                "{case}"
            );
            assert!(
                record.is_none_or(|(_, _, waits)| waits.is_empty()),
                "{case}"
            );
        }
        assert!(waited > 5, "{store:?}: {waited}");
    }
}

/// The user lets the store win over an edit of the file.
#[test]
fn an_answer_against_the_file_takes_no_line_away_that_only_this_file_has() {
    const ON_P: &str = "page block:p1\ntwo {m}";
    const ON_Q: &str = "page block:q\none {l}\n>below {n}";
    let page_text = MarkedLines
        .render(&file(), &lines_of(ON_P))
        .expect("a page")
        .text;
    for edit in [
        "page block:p1\none {l}\n>below {n}\nmine {m}",
        "page block:p1\nmine {m}",
    ] {
        for (store, page, with) in [
            (vec![ON_P, ON_Q], Some(TextHash::of(&page_text)), ON_Q),
            (vec![LINE], None, LINE),
        ] {
            for (other, arrived) in others(with, "page block:q\n") {
                let case = format!("{edit:?} {store:?} {other:?}");
                let saw = Versions {
                    file: Some(TextHash::of(edit)),
                    page,
                };
                let refusal = crate::record::Refusal {
                    cause: Cause::NoPage(Reason("a test".into())),
                    saw: saw.file,
                    names: BTreeSet::new(),
                    page: saw.page,
                };
                let record = FileRecord {
                    refusal: Some(refusal),
                    ..synced(BASE, None)
                };
                let answer = Answer {
                    choice: Choice::RewriteFromStore,
                    saw,
                    by: By::User,
                };
                let pages = Pages::new(text(edit), &store);
                let job = Job::Answer(Asked::File(file()), answer);
                let end = pages.run(job, &record, other.as_ref());
                assert!(
                    pages.world.applied.lock().expect("no panic").is_empty(),
                    "{case}"
                );
                if page.is_none() && !arrived {
                    let told = Reason("the answer cannot be carried out now".into());
                    assert_eq!(end.failed, Some(told), "{case}");
                    assert_eq!(pages.text().as_deref(), Some(edit), "{case}");
                    assert!(end.kept.is_empty(), "{case}");
                    continue;
                }
                assert_eq!(end.kept.len(), 1, "{case}");
                let Some((_, _, waits)) = saved(&end) else {
                    assert!(page.is_none(), "{case}");
                    assert_eq!(pages.text(), None, "{case}");
                    continue;
                };
                let n_arrived = arrived || other.is_some_and(|o| o.waits.is_some());
                let now = pages.text().expect("a file");
                assert_eq!(now.contains("{l}"), !arrived, "{case}");
                assert_eq!(now.contains("{n}"), !n_arrived, "{case}");
                assert!(now.contains("two {m}") && !now.contains("mine"), "{case}");
                assert_eq!(waits.is_empty(), arrived, "{case}");
                assert_eq!(new_record(&end).refusal, None, "{case}");
            }
        }
    }
}

/// The page p1 was a line of q and is a page again.
#[test]
fn a_line_that_is_a_page_again_leaves_the_other_file_when_its_own_file_has_it() {
    let store = [BASE, "page block:q\nother {z}"];
    let mut record = synced(BASE, None);
    record.waits = vec![Wait {
        row: Row::Page(q()),
        held: crate::record::Held::Nothing,
    }];
    let of_q = Other {
        base: LINE,
        now: text(LINE),
        waits: None,
    };
    let pages = Pages::new(text(BASE), &store);
    let end = pages.run(Job::WriteOut(p1()), &record, Some(&of_q));
    assert_eq!(pages.text().as_deref(), Some(BASE));
    assert_eq!(new_record(&end).waits, []);

    for (own, _) in others(BASE, "page block:p1\n") {
        let case = format!("{own:?}");
        let arrived: BTreeSet<LineId> = match &own {
            Some(Other {
                base,
                now: DiskSeen::Text(now),
                waits,
            }) => (ids(base).intersection(&ids(&now.text)))
                .filter(|&id| waits.map(EntityUri::block).as_ref() != Some(id))
                .cloned()
                .collect(),
            _ => BTreeSet::new(),
        };
        let pages = Pages::new(text(LINE), &store);
        let record = FileRecord {
            file: q_file(),
            page: q(),
            ..synced(LINE, None)
        };
        let end = pages.run_beside(Job::WriteOut(q()), &record, (file(), p1()), own.as_ref());
        let left: BTreeSet<LineId> = ids(LINE).difference(&arrived).cloned().collect();
        assert_eq!(ids(&pages.text().expect("a file")), left, "{case}");
        let waits = &new_record(&end).waits;
        let waits = waits.iter().any(|w| w.row == Row::Page(p1()));
        assert_eq!(waits, left.len() > 2, "{case}");
    }
}

/// [`Pages`] in a store where p1 lost its page mark and stands at the root: the
/// stores still show p1 as the page of its file, and its lines as below no
/// page.
struct NoMark<'a>(&'a Pages);

#[async_trait]
impl StorePort for NoMark<'_> {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let mut view = self.0.view(wants).await?;
        for now in view.lines.values_mut() {
            if let LineNow::Elsewhere { page, block } = now
                && *page == p1()
            {
                let mut block = block.clone();
                if block.block.id == p1() {
                    block.place.parent = EntityUri::no_parent();
                }
                *now = LineNow::NotReachable(block);
            }
        }
        Ok(view)
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        self.0.apply(change).await
    }

    async fn apply_decided(
        &self,
        _: &Wants,
        _: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        unimplemented!()
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        StorePort::save(self.0, doc).await
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        unimplemented!()
    }
}

/// #2756: p1 lost its mark, went below q, and came straight back to the root.
/// Holon wrote its lines into the file of q, and the own file of p1 shows them:
/// they leave the file of q, as for a page with its mark.
#[test]
fn a_line_of_a_page_without_its_mark_that_is_back_at_the_root_leaves_the_other_file() {
    let store = [BASE, "page block:q\nother {z}"];
    let pages = Pages::new(text(LINE), &store);
    let record = FileRecord {
        file: q_file(),
        page: q(),
        ..synced(LINE, None)
    };
    let own = Other {
        base: BASE,
        now: text(BASE),
        waits: None,
    };
    let own = Pages::other_beside((file(), p1()), &own);
    let end = pages.run_in(&NoMark(&pages), Job::WriteOut(q()), &record, Some(own));
    let after = pages.text().expect("a file");
    eprintln!(
        "NOMARK file of q: {after:?}\nNOMARK record: {:#?}",
        new_record(&end)
    );
    assert_eq!(ids(&after), ids("page block:q\nother {z}"), "{after:?}");
}

/// #2756: as above, and a person changes the words of l in the file of q. The
/// new words come into Holon, or a kept copy holds them and a note names l;
/// a later write does not put the old text over them in silence.
#[test]
fn an_edit_in_the_other_file_of_a_line_below_a_page_without_its_mark_is_not_lost() {
    const EDITED: &str = "page block:q\nother {z}\na {p1}\n>mine {l}\n>>below {n}\n>two {m}";
    let store = [BASE, "page block:q\nother {z}"];
    let own = Other {
        base: BASE,
        now: text(BASE),
        waits: None,
    };
    let record = FileRecord {
        file: q_file(),
        page: q(),
        ..synced(LINE, None)
    };
    let mut wrong = Vec::new();
    for marked in [true, false] {
        let pages = Pages::new(text(EDITED), &store);
        let no_mark = NoMark(&pages);
        let asked: &dyn StorePort = if marked { &pages } else { &no_mark };
        let beside = || Some(Pages::other_beside((file(), p1()), &own));
        let end = pages.run_in(asked, Job::TakeIn(q_file()), &record, beside());
        let writes = writes_of(&pages);
        let into_holon = writes.iter().any(|w| {
            matches!(w, BlockWrite::SetField { block, value: Some(holon_api::Value::String(v)), .. }
                if *block == EntityUri::block("l") && v.contains("mine"))
        });
        let copies = pages.world.copies.lock().expect("no panic").clone();
        let copied = copies.iter().any(|t| t.contains("mine"));
        let notes = told(&end);
        let kept_rows = end.kept.clone();
        let named = format!("{notes:?}").contains("block:l");
        let taken = new_record(&end);
        let written = pages.run_in(asked, Job::WriteOut(q()), &taken, beside());
        let after = pages.text().expect("a file");
        eprintln!(
            "EDIT2756 marked {marked}: writes {writes:?}\n  copies {copies:?} (kept rows {kept_rows:?})\n  notes {notes:?}\n  \
             base after take-in {:?}\n  q.org after the next write {after:?}\n  kept rows of the write, all copies {:?}",
            taken.base,
            (
                written.kept.len(),
                pages.world.copies.lock().expect("no panic").clone()
            )
        );
        if !into_holon && !(copied && named) {
            wrong.push(format!(
                "marked {marked}: the words \"mine\" are in no store write, copy and note"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A person renamed the file of p1, another file took its old path, and Holon
/// made p1 a line of q. The old name goes without a note, and a title that
/// Holon gave after the last sync goes with one.
#[test]
fn a_renamed_file_of_a_line_tells_only_a_title_of_holon() {
    const OLD_NAME: &str = "page block:q\nother {z}\na {p1}\n>one {l}\n>two {m}";
    const MORE_WORDS: &str = "page block:q\nother {z}\na more {p1}\n>one {l}\n>two {m}";
    const NEW_TITLE: &str = "page block:q\nother {z}\nb {p1}\n>one {l}\n>two {m}";
    let old_file = FileKey::parse("a.org").expect("a path");
    let renamed = FileKey::parse("c.org").expect("a path");
    for (of_q, has_row, told) in [
        (OLD_NAME, true, None),
        (MORE_WORDS, true, Some("a more")),
        (NEW_TITLE, true, Some("b")),
        (OLD_NAME, false, Some("a")),
    ] {
        let mut pages = Pages::new(text(BASE), &[of_q]);
        pages.world.format = &super::title::NamedLines;
        pages.world.no_file = has_row.then(|| NoFile {
            page: p1(),
            why: WhyNoFile::Replaced {
                by: EntityUri::block("p2"),
                at: old_file.clone(),
            },
            base: synced(BASE, None).base,
            base_file: old_file.clone(),
            lines: BTreeMap::new(),
            store: None,
            state: None,
        });
        let mut run = pages.world.job(Job::TakeIn(renamed.clone()), None);
        run.ports.store = &pages;
        let end = now(run.finish());
        assert_eq!(
            super::title::old_titles(&end),
            Vec::from_iter(told),
            "{of_q} {has_row}: {end:?}"
        );
    }
}

/// Holon made the page q a line of the page p1 and wrote the file of p1. The
/// user deletes lines there before the old file of q is gone. Only an edit that
/// nobody read in the old file brings lines below q back. When q itself is cut,
/// the old file stays: it is the file of the page q again.
#[test]
fn a_line_deleted_in_the_new_file_of_a_line_comes_back_only_for_an_edit_in_the_old_file() {
    const NEW: &str = "page block:p1\none {l}\na {q}\n>below {n}\n>>last {k}";
    const OLD: &str = "page block:q\nbelow {n}\n>last {k}";
    const EDITED: &str = "page block:q\nbelow {n}\n>last more {k}";
    // The same with the names of the two pages exchanged: the job of a test is
    // always one of p1.
    fn exchanged(text: &str) -> &'static str {
        let text = text.replace("p1", "?").replace('q', "p1");
        text.replace('?', "q").leak()
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Turn {
        ReadNew,
        WriteNew,
        WriteOld,
    }
    use Turn::*;
    let orders = [
        [ReadNew, WriteNew, WriteOld],
        [ReadNew, WriteOld, WriteNew],
        [WriteNew, ReadNew, WriteOld],
        [WriteNew, WriteOld, ReadNew],
        [WriteOld, ReadNew, WriteNew],
        [WriteOld, WriteNew, ReadNew],
    ];
    for (saved, back) in [
        ("page block:p1\none {l}\na {q}\n>below {n}", &["k"][..]),
        ("page block:p1\none {l}\na {q}", &["k", "n"]),
        // "Page p1 is back in a.outline" (LEFTOVERSTANDS1987): the line q waits
        // for that, and no note is needed.
        ("page block:p1\none {l}", &[]),
        ("page block:p1\na {q}\n>below {n}\n>>last {k}", &[]),
    ] {
        let edited = Other {
            base: OLD,
            now: text(EDITED),
            waits: None,
        };
        let pages = Pages::new(text(saved), &[NEW]);
        let end = pages.run(Job::TakeIn(file()), &synced(NEW, None), Some(&edited));
        let mut notes = put_back(&end);
        notes.sort();
        assert_eq!(notes, back, "{saved:?} beside an edit");
        let page_again = !saved.contains("{q}");
        for order in orders {
            let case = format!("{saved:?} {order:?}");
            let mut new_file = saved.to_string();
            let mut new_record_now = synced(NEW, None);
            let mut old_file = Some(OLD);
            let mut store: &'static str = NEW;
            let mut notes = Vec::new();
            for turn in order.into_iter().cycle().take(9) {
                let base = known(&new_record_now);
                if turn == WriteOld {
                    if old_file.is_none() {
                        continue;
                    }
                    let pages = Pages::new(text(exchanged(OLD)), &[exchanged(store)]);
                    let other = Other {
                        base: exchanged(&base),
                        now: text(exchanged(&new_file)),
                        waits: None,
                    };
                    let record = synced(exchanged(OLD), None);
                    pages.run(Job::WriteOut(p1()), &record, Some(&other));
                    old_file = pages.text().map(|_| OLD);
                    continue;
                }
                // The net starts a take-in only for a text that is news.
                if (turn == ReadNew) == (new_file == base) {
                    continue;
                }
                let pages = Pages::new(text(&new_file), &[store]);
                let other = old_file.map(|now| Other {
                    base: OLD,
                    now: text(now),
                    waits: None,
                });
                let job = match turn {
                    ReadNew => Job::TakeIn(file()),
                    _ => Job::WriteOut(p1()),
                };
                let end = pages.run(job, &new_record_now, other.as_ref());
                notes.extend(put_back(&end));
                if turn == ReadNew && !page_again {
                    store = saved;
                }
                let changes = &end.after.as_ref().expect("no failure").changes;
                for change in changes {
                    if let RecordChange::Record(record) = change {
                        new_record_now = (**record).clone();
                    }
                }
                new_file = pages.text().expect("the page is there");
            }
            assert!(notes.is_empty(), "{case}: {notes:?}");
            assert_eq!(ids(&new_file), ids(saved), "{case}");
            assert_eq!(old_file.is_some(), page_again, "{case}");
            if page_again {
                continue;
            }
            assert!(new_record_now.lines.is_empty(), "{case}");
            assert!(new_record_now.waits.is_empty(), "{case}");
        }
    }
}

fn known(record: &FileRecord) -> String {
    let Base::Known { text, .. } = &record.base else {
        panic!("no last sync: {record:?}")
    };
    text.to_string()
}

/// The page p1 is deleted, l lives on q since before, and the user cut it from
/// the file of q while the file of p1 still shows it.
#[test]
fn the_file_of_a_deleted_page_goes_when_the_user_deleted_the_rest_of_its_lines() {
    const OLD: &str = "page block:p1\none {l}";
    const Q: &str = "page block:q\nother {z}\none {l}";
    const CUT: &str = "page block:q\nother {z}";
    const C: &str = "page block:c\nlast {k}";
    const HAD: &str = "page block:c\nlast {k}\none {l}";
    let third = FileKey::parse("c.org").expect("a path");
    for (marked, of_c, goes) in [
        (true, None, true),
        (false, None, false),
        (true, Some((C, text(C))), true),
        (true, Some((HAD, text(HAD))), true),
        (true, Some((C, text(HAD))), false),
        (
            true,
            Some((HAD, DiskSeen::Unreadable(Reason("in use".into())))),
            false,
        ),
    ] {
        let case = format!("{marked} {of_c:?}");
        let pages = Pages::new(text(OLD), &[Q, C]);
        let mut run = pages
            .world
            .job(Job::WriteOut(p1()), Some(&synced(OLD, None)));
        run.ports.store = &pages;
        let mut rows = BTreeSet::from([Row::OnDisk(q_file()), Row::Record(q_file())]);
        let of_q = FileRecord {
            file: q_file(),
            page: q(),
            lines: (marked.then(|| (EntityUri::block("l"), cut("l", Q))))
                .into_iter()
                .collect(),
            ..synced(Q, None)
        };
        let mut records = BTreeMap::from([(q_file(), Arc::new(of_q))]);
        {
            let mut files = pages.world.other_files.lock().expect("no panic");
            files.insert(q_file(), text(CUT));
            if let Some((base, now)) = of_c {
                files.insert(third.clone(), now);
                rows.insert(Row::OnDisk(third.clone()));
                let of_c = FileRecord {
                    file: third.clone(),
                    page: EntityUri::block("c"),
                    ..synced(base, None)
                };
                records.insert(third.clone(), Arc::new(of_c));
            }
        }
        run.given.holders = Arc::new(BTreeMap::from([(EntityUri::block("l"), rows)]));
        run.given.records = Arc::new(records);
        let end = now(run.finish());
        assert_eq!(pages.text().is_none(), goes, "{case}");
        let changes = end.after.expect("no failure").changes;
        let told = changes.iter().any(|c| matches!(c, RecordChange::Notes(_)));
        assert!(!told, "{case}");
    }
}

/// The user cuts `m`, and another file shows it. A second file of the page, a
/// copy that Holon kept or a refused file, keeps no line in Holon.
#[test]
fn a_cut_line_waits_only_for_a_file_that_holon_reads_in() {
    const CUT: &str = "page block:p1\none {l}\n>below {n}";
    let other = |page, base, refusal| FileRecord {
        file: q_file(),
        page,
        base,
        refusal,
        ..synced("", None)
    };
    let refused = Refusal {
        cause: Cause::SecondFile { home: file() },
        saw: Some(TextHash::of(BASE)),
        names: BTreeSet::new(),
        page: None,
    };
    let with_m = "page block:q\ntwo {m}";
    for (name, shows, record, waits) in [
        ("a kept copy", BASE, None, false),
        (
            "a refused second file",
            BASE,
            Some(other(p1(), Base::None, Some(refused))),
            false,
        ),
        ("a new file of another page", with_m, None, true),
        (
            "the file of another page",
            with_m,
            Some(other(q(), synced("page block:q", None).base, None)),
            true,
        ),
    ] {
        let pages = Pages::new(text(CUT), &[BASE]);
        let beside = (q_file(), &text(shows), record, MarkedLines.ids_in(shows));
        let end = pages.run_with(Job::TakeIn(file()), &synced(BASE, None), Some(beside));
        let applied = pages.world.applied.lock().expect("no panic");
        let deleted = (applied.iter().flat_map(|c| &c.writes))
            .any(|w| *w == BlockWrite::Delete(EntityUri::block("m")));
        let new = new_record(&end);
        assert_eq!(deleted, !waits, "{name}");
        assert_eq!(!new.lines.is_empty(), waits, "{name}: {:?}", new.lines);
        assert_eq!(!new.waits.is_empty(), waits, "{name}: {:?}", new.waits);
    }
}

/// The user cut `m`, and the store has it on the page q. A stop came before the
/// record of the file of q was saved, so nothing names `m` in that file.
#[test]
fn a_line_that_a_stopped_take_in_moved_is_not_put_back() {
    for (name, shows, notes) in [
        ("its new file shows it", "page block:q\ntwo {m}", &[][..]),
        ("its new file lacks it", "page block:q", &["m"]),
    ] {
        let store = ["page block:p1\none {l}", "page block:q\ntwo {m}"];
        let pages = Pages::new(text(store[0]), &store);
        let of_q = FileRecord {
            file: q_file(),
            page: q(),
            ..synced("page block:q", Some(TakenText::NotKnown))
        };
        let beside = (q_file(), &text(shows), Some(of_q), BTreeSet::new());
        let base = synced("page block:p1\none {l}\ntwo {m}", None);
        let end = pages.run_with(Job::TakeIn(file()), &base, Some(beside));
        assert_eq!(put_back(&end), notes, "{name}");
    }
}

/// An older store has `m` on the page q, whose file and record do not name it.
/// The file of p1 shows it: the line goes there, and `n`, which stood below it,
/// stays in its file.
#[test]
fn a_line_that_an_older_store_has_on_another_page_goes_without_those_of_that_file() {
    const PASTED: &str = "page block:p1\none {l}\ntwo {m}";
    const WITHOUT: &str = "page block:q\nunder {n}";
    let m = EntityUri::block("m");
    for (name, base, of_q, moves) in [
        ("a new paste", "page block:p1\none {l}", WITHOUT, true),
        ("a paste that was taken in", PASTED, WITHOUT, true),
        (
            "Holon moved it",
            PASTED,
            "page block:q\ntwo {m}\n>under {n}",
            false,
        ),
    ] {
        let store = [
            "page block:p1\none {l}",
            "page block:q\ntwo {m}\n>under {n}",
        ];
        let mut pages = Pages::new(text(PASTED), &store);
        pages.world.older = true;
        let files = &pages.world.other_files;
        (files.lock().expect("no panic")).insert(q_file(), text(of_q));
        let record = FileRecord {
            file: q_file(),
            page: q(),
            ..synced(of_q, None)
        };
        let own = synced(base, None);
        let mut run = pages.world.job(Job::TakeIn(file()), Some(&own));
        run.ports.store = &pages;
        run.given.homes = Arc::new(Mutex::new(BTreeMap::from([(q(), Arc::new(record))])));
        run.given.notes = Arc::new([LineNote::PutBack {
            line: m.clone(),
            seen: TextHash::of("two"),
        }]);
        let end = now(run.finish());
        let applied = pages.world.applied.lock().expect("no panic");
        let places: BTreeMap<_, _> = (applied.iter().flat_map(|c| &c.writes))
            .filter_map(|w| match w {
                BlockWrite::Move { block, place } => Some((block.clone(), place.parent.clone())),
                _ => None,
            })
            .collect();
        let wanted = [(m.clone(), p1()), (EntityUri::block("n"), q())];
        let wanted = if moves { wanted.to_vec() } else { Vec::new() };
        assert_eq!(places, BTreeMap::from_iter(wanted), "{name}");
        let changes = end.after.expect("no failure").changes;
        let ended =
            (changes.iter()).any(|c| matches!(c, RecordChange::Notes(notes) if notes.is_empty()));
        assert_eq!(ended, moves, "{name}: the note that the line was put back");
    }
}

/// The file of p1 lost its path while a write was open, so its record has no
/// version of the store. The store has `m` on the page q: it stays there, and
/// one note tells it, but only when Holon cannot know that it moved the line.
#[test]
fn a_line_on_another_page_of_a_store_of_unknown_age_stays_there_with_one_note() {
    const PASTED: &str = "page block:p1\none {l}\ntwo {m}";
    const WITHOUT: &str = "page block:q\nunder {n}";
    const MOVED: &str = "page block:q\ntwo {m}\nunder {n}";
    let version = synced(PASTED, None).store;
    assert!(version.is_some());
    for (name, store, doubt, of_q, told) in [
        ("no version", None, true, WITHOUT, true),
        ("no version, and Holon moved it", None, true, MOVED, false),
        (
            "the version is known",
            version.clone(),
            true,
            WITHOUT,
            false,
        ),
        ("no doubt", version, false, WITHOUT, false),
    ] {
        let pages = Pages::new(text(PASTED), &["page block:p1\none {l}", MOVED]);
        let own = FileRecord {
            store,
            ..synced(PASTED, doubt.then_some(TakenText::NotKnown))
        };
        let record = FileRecord {
            file: q_file(),
            page: q(),
            ..synced(of_q, None)
        };
        let beside = (
            q_file(),
            &text(of_q),
            Some(record),
            MarkedLines.ids_in(of_q),
        );
        let end = pages.run_with(Job::TakeIn(file()), &own, Some(beside));
        let applied = pages.world.applied.lock().expect("no panic");
        let m = EntityUri::block("m");
        let moved = (applied.iter().flat_map(|c| &c.writes))
            .any(|w| matches!(w, BlockWrite::Move { block, .. } if *block == m));
        assert!(!moved, "{name}: a move of Holon is undone");
        let changes = end.after.expect("no failure").changes;
        let notes: Vec<LineNote> = (changes.into_iter())
            .filter_map(|c| match c {
                RecordChange::Notes(notes) => Some(notes),
                _ => None,
            })
            .flatten()
            .collect();
        let wanted = told.then(|| LineNote::Lacking {
            page: q(),
            by: None,
            lines: [m].into(),
        });
        assert_eq!(notes, Vec::from_iter(wanted), "{name}");
    }
}

/// Holon put `l` back after a cut. The note about it ends when the user pastes
/// the line, onto its page or onto another one, and only then. All ways that
/// `l` can stand in a file after the cut, not drawn ones.
#[test]
fn a_note_that_a_line_was_put_back_ends_when_the_user_pastes_it() {
    const CUT: &str = "page block:p1\ntwo {m}";
    const HERE: [&str; 1] = ["page block:p1\ntwo {m}\nnew {l}"];
    const ON_Q: [&str; 2] = [CUT, "page block:q\nnew {l}"];
    let write = exchange(CUT, HERE[0]);
    let on_q = |shows: &'static str| Other {
        base: shows,
        now: text(shows),
        waits: None,
    };
    let (q_shows, q_lacks) = (on_q(ON_Q[1]), on_q("page block:q"));
    for (name, store, shows, write, other, ends) in [
        ("edited", &HERE[..], "two {m}\nmine {l}", None, None, true),
        (
            "as Holon has it",
            &HERE,
            "new {l}\ntwo {m}",
            None,
            None,
            true,
        ),
        ("not pasted", &HERE, "two {m}\n3 {n}", None, None, false),
        (
            "Holon wrote it, and the user edits beside it",
            &HERE,
            "two {m}\nnew {l}\n3 {n}",
            Some(&write),
            None,
            false,
        ),
        (
            "from another page",
            &ON_Q,
            "two {m}\nold {l}",
            None,
            Some(&q_lacks),
            true,
        ),
        (
            "a copy beside the line",
            &ON_Q,
            "two {m}\nold {l}",
            None,
            Some(&q_shows),
            false,
        ),
    ] {
        let disk = DiskSeen::Text(Shown {
            stamp: Stamp {
                modified_ns: 2,
                ..shown("").stamp
            },
            ..shown(&format!("page block:p1\n{shows}"))
        });
        let mut pages = Pages::new(disk, store);
        pages.world.in_slot = match write {
            Some(_) => SlotSeen::Stamp(shown("").stamp),
            None => SlotSeen::Empty,
        };
        let note = LineNote::PutBack {
            line: EntityUri::block("l"),
            seen: TextHash::of("new"),
        };
        pages.notes = vec![note.clone()];
        let record = FileRecord {
            open_write: write.cloned(),
            ..synced(CUT, None)
        };
        let end = pages.run(Job::TakeIn(file()), &record, other);
        let changes = &end.after.as_ref().expect("no failure").changes;
        let after = (changes.iter()).find_map(|c| match c {
            RecordChange::Notes(notes) => Some(notes),
            _ => None,
        });
        let stands = after.unwrap_or(&pages.notes).contains(&note);
        assert_eq!(stands, !ends, "{name}: {changes:?}");
    }
}

/// The user puts a text of another page, with the line `m`, over the file of q.
/// The file of q can have a new name, so `m` waits until a listing proved that
/// no file names q.
#[test]
fn a_replaced_page_hears_that_its_line_went_to_the_new_page_of_its_file() {
    let of_q = "page block:q\nunder {n}\ntwo {m}";
    let m = EntityUri::block("m");
    let pages = Pages::new(
        text("page block:p1\none {l}\ntwo {m}"),
        &["page block:p1\none {l}", of_q],
    );
    let moves_of_m = || {
        let applied = pages.world.applied.lock().expect("no panic");
        let writes = applied.iter().flat_map(|c| c.writes.clone());
        let of_m = writes.filter(|w| match w {
            BlockWrite::Create { block, .. } => block.block.id == m,
            BlockWrite::SetField { block, .. }
            | BlockWrite::Move { block, .. }
            | BlockWrite::Delete(block) => *block == m,
        });
        of_m.collect::<Vec<_>>()
    };
    let record = FileRecord {
        page: q(),
        ..synced(of_q, None)
    };
    let end = pages.run_with(Job::TakeIn(file()), &record, None);
    assert_eq!(moves_of_m(), [], "it stands on q");
    let changes = end.after.expect("no failure").changes;
    let told = |changes: &[RecordChange]| {
        (changes.iter()).any(|c| matches!(c, RecordChange::Notes(notes) if !notes.is_empty()))
    };
    assert!(!told(&changes), "{changes:?}");
    let own = (changes.iter()).find_map(|c| match c {
        RecordChange::Record(record) => Some((**record).clone()),
        _ => None,
    });
    let own = own.expect("p1 has the file");
    assert!(own.lines.contains_key(&m), "{:?}", own.lines);
    let row = changes.iter().find_map(|c| match c {
        RecordChange::NoFile(row) => Some(row.clone()),
        _ => None,
    });
    let row = row.expect("q lost its path");
    assert_eq!((&row.page, &row.lines), (&q(), &BTreeMap::new()));

    let mut run = pages.world.job(Job::TakeIn(file()), Some(&own));
    run.ports.store = &pages;
    run.given.without_file = Arc::new(BTreeMap::from([(q(), row)]));
    let after = now(run.finish()).after.expect("no failure");
    let moved = moves_of_m();
    assert!(
        matches!(&moved[..], [BlockWrite::Move { place, .. }] if place.parent == p1()),
        "{moved:?}"
    );
    assert!(!told(&after.changes), "{:?}", after.changes);
    let marks = BTreeMap::from([(m.clone(), LineMark::Copy)]);
    assert_eq!(after.rows_learn, BTreeMap::from([(q(), marks)]));
    let own = (after.changes.iter()).find_map(|c| match c {
        RecordChange::Record(record) => Some(record),
        _ => None,
    });
    assert!(!own.expect("a new sync").lines.contains_key(&m));
}

/// The user drops lines of a page and orders the others anew, and Holon changed
/// nothing: the store has the lines of the file in their order. All texts of
/// four lines, each line once.
#[test]
fn a_text_that_drops_lines_and_moves_others_goes_into_the_store() {
    fn texts(left: &[&'static str]) -> Vec<Vec<&'static str>> {
        let mut out = vec![Vec::new()];
        for line in left {
            let rest: Vec<_> = left.iter().copied().filter(|l| l != line).collect();
            out.extend(texts(&rest).into_iter().map(|mut text| {
                text.insert(0, *line);
                text
            }));
        }
        out
    }
    const HELD: &str = "page block:p1\n1 {a}\n2 {b}\n3 {c}\n4 {d}";
    // A text without a line is a question to the user.
    for lines in texts(&["1 {a}", "2 {b}", "3 {c}", "4 {d}"]).iter().skip(1) {
        let shows = format!("page block:p1\n{}", lines.join("\n"));
        let pages = Pages::new(text(&shows), &[HELD]);
        let end = pages.run(Job::TakeIn(file()), &synced(HELD, None), None);
        assert!(end.after.is_some(), "{shows}");
        let id = |line: &StoredBlock| line.block.id.clone();
        let mut store: Vec<LineId> = lines_of(HELD).iter().skip(1).map(id).collect();
        let applied = pages.world.applied.lock().expect("no panic");
        for write in applied.iter().flat_map(|c| &c.writes) {
            match write {
                BlockWrite::Move { block, place } => {
                    store.retain(|id| id != block);
                    let at = (place.after.as_ref()).map_or(0, |up| {
                        1 + store.iter().position(|id| id == up).expect("up")
                    });
                    store.insert(at, block.clone());
                }
                BlockWrite::Delete(id) => store.retain(|other| other != id),
                other => panic!("{shows}: {other:?}"),
            }
        }
        let wanted: Vec<LineId> = lines_of(&shows).iter().skip(1).map(id).collect();
        assert_eq!(store, wanted, "{shows}");
    }
}

/// All cases, not drawn ones: where the line of the slot text lives, and who
/// brought it there.
#[test]
fn a_line_pasted_into_a_slot_comes_in_when_its_old_page_loses_it() {
    const ALONE: &str = "page block:p1\n1 {l}";
    const WITH: &str = "page block:p1\n1 {l}\n3 {x}";
    let x = || BTreeSet::from([EntityUri::block("x")]);
    let none = BTreeSet::new;
    for (old, before, there, after, made) in [
        (ALONE, none(), true, x(), false),
        (WITH, x(), true, x(), false),
        (WITH, x(), false, none(), true),
        // Holon moved it from this page, and it went there.
        (WITH, none(), true, none(), false),
        (WITH, none(), false, none(), false),
        (ALONE, none(), false, none(), true),
    ] {
        let case = format!("{old:?}, {before:?}, on its old page {there}");
        let of_q = if there {
            "page block:q\n3 {x}"
        } else {
            "page block:q\n4 {y}"
        };
        let mut pages = Pages::new(text(ALONE), &[ALONE, of_q]);
        let row = SlotRow {
            pasted: before,
            ..slot_row(old)
        };
        pages.world.slot = Some((row, WITH));
        let job = Job::TakeSlot(SlotName("slot".into()));
        let end = pages.run_beside(job, &synced(ALONE, None), (q_file(), q()), None);
        let changes = end.after.expect("an end").changes;
        let row = changes.iter().find_map(|c| match c {
            RecordChange::Slot(row) => Some(row),
            _ => None,
        });
        let row = row.unwrap_or_else(|| panic!("{case}: {changes:?}"));
        assert_eq!(row.pasted, after, "{case}");
        let made_now = writes_of(&pages).iter().any(
            |w| matches!(w, BlockWrite::Create { block, .. } if block.block.id == EntityUri::block("x")),
        );
        assert_eq!(made_now, made, "{case}");
    }
}

/// All cases, not drawn ones: what the slot, the store and the old file show,
/// and whether a person saved the page after the slot.
#[test]
fn a_cut_line_that_holon_typed_into_goes_to_the_page_of_its_paste_in_a_slot() {
    const ALONE: &str = "page block:p1\n1 {l}";
    const SYNCED: &str = "page block:q\n4 {y}\none {x}";
    const TYPED: &str = "page block:q\n4 {y}\none more {x}";
    const PASTED: &str = "page block:p1\n1 {l}\none {x}";
    const OLDER: &str = "page block:p1\n1 {l}\nold {x}";
    let cut = || text("page block:q\n4 {y}");
    let x = EntityUri::block("x");
    for (name, store, slot, now, saved, moves) in [
        ("cut and pasted", TYPED, PASTED, cut(), None, true),
        ("Holon typed nothing", SYNCED, PASTED, cut(), None, false),
        ("an older text", TYPED, OLDER, cut(), None, false),
        (
            "saved without it later",
            TYPED,
            PASTED,
            cut(),
            Some(2),
            false,
        ),
        (
            "back in its old file",
            TYPED,
            PASTED,
            text(SYNCED),
            None,
            false,
        ),
        ("no old file", TYPED, PASTED, gone(), None, false),
    ] {
        let mut pages = Pages::new(text(ALONE), &[ALONE, store]);
        pages.world.slot = Some((slot_row(ALONE), slot));
        let record = FileRecord {
            saved: saved.map(|modified_ns| Stamp {
                modified_ns,
                ..shown(ALONE).stamp
            }),
            ..synced(ALONE, None)
        };
        let other = Other {
            base: SYNCED,
            now,
            waits: None,
        };
        let job = Job::TakeSlot(SlotName("slot".into()));
        let end = pages.run_beside(job, &record, (q_file(), q()), Some(&other));
        let writes = writes_of(&pages);
        let moved = |w: &BlockWrite| matches!(w, BlockWrite::Move { block, place } if *block == x && place.parent == p1());
        assert_eq!(writes.iter().any(moved), moves, "{name}: {writes:?}");
        let typed_over =
            |w: &BlockWrite| matches!(w, BlockWrite::SetField { block, .. } if *block == x);
        // Such a text is no last sync, so it is an edit: it goes over the one
        // of Holon, which stays in a kept copy.
        let edited = name == "an older text";
        assert_eq!(writes.iter().any(typed_over), edited, "{name}: {writes:?}");
        assert_eq!(end.kept.len(), usize::from(edited), "{name}");
        let changes = end.after.expect("an end").changes;
        let told = changes.iter().any(|c| {
            matches!(c, RecordChange::OtherMarks(other)
                if other.file == q_file() && other.marks.get(&x) == Some(&LineMark::Copy))
        });
        assert_eq!(told, moves, "{name}: {changes:?}");
    }
}

/// Two cases, not drawn ones: who brought the new word into the store.
#[test]
fn a_cut_line_goes_when_its_new_word_came_with_the_paste_into_a_slot() {
    const BASE: &str = "page block:p1\n1 {l}\n3 {x}";
    for pasted in [false, true] {
        let pages = Pages::new(
            text("page block:p1\n1 {l}"),
            &["page block:p1\n1 {l}\n5 {x}", "page block:q\n4 {y}"],
        );
        let row = SlotRow {
            page: q(),
            file: q_file(),
            pasted: (pasted.then(|| EntityUri::block("x")).into_iter()).collect(),
            ..slot_row("page block:q\n4 {y}\n5 {x}")
        };
        let record = synced(BASE, None);
        let mut run = pages.world.job(Job::TakeIn(file()), Some(&record));
        run.ports.store = &pages;
        run.given.holder_slots = vec![row].into();
        let end = now(run.finish());
        assert!(end.after.is_some(), "{pasted}");
        let x = EntityUri::block("x");
        let writes = writes_of(&pages);
        assert_eq!(
            writes.contains(&BlockWrite::Delete(x)),
            pasted,
            "{writes:?}"
        );
    }
}

/// All cases, not drawn ones: where the original lives, whether a take-in saw
/// the paste before, what the old file shows, what the user edits, and a second
/// edit of the same line.
#[test]
fn an_edited_copy_in_a_slot_leaves_its_line_as_it_is() {
    const ALONE: &str = "page block:p1\n1 {l}";
    const HELD: &str = "page block:p1\n1 {l}\none {x}\n>below {c}";
    const OF_Q: &str = "page block:q\n4 {y}";
    const WITH: &str = "page block:q\n4 {y}\none {x}\n>below {c}";
    let of_q = |base, now| {
        Some(Other {
            base,
            now,
            waits: None,
        })
    };
    let unread = || DiskSeen::Unreadable(Reason("in use".into()));
    let (x, c) = (EntityUri::block("x"), EntityUri::block("c"));
    let take =
        |store: [&'static str; 2], row: SlotRow, shown: &'static str, other: Option<&Other>| {
            let mut pages = Pages::new(text(store[0]), &store);
            pages.world.slot = Some((row, shown));
            let job = Job::TakeSlot(SlotName("slot".into()));
            let end = pages.run_beside(job, &synced(store[0], None), (q_file(), q()), other);
            let kept = end.kept.len();
            let changes = end.after.expect("an end").changes;
            let row = changes.into_iter().find_map(|c| match c {
                RecordChange::Slot(row) => Some(row),
                _ => None,
            });
            (writes_of(&pages), row.expect("the slot was taken in"), kept)
        };
    // The lines with a new text, and the ones that were made with it.
    let news = |writes: &[BlockWrite]| {
        let (mut set, mut made) = (Vec::new(), Vec::new());
        for write in writes {
            match write {
                BlockWrite::SetField {
                    block,
                    value: Some(holon_api::Value::String(new)),
                    ..
                } => set.push((block.clone(), new.clone())),
                BlockWrite::Create { block, .. } => made.push(block.clone()),
                other => panic!("{other:?}"),
            }
        }
        (set, made)
    };
    let here = [
        (None, false),
        (of_q(OF_Q, text(OF_Q)), false),
        (of_q(WITH, text(WITH)), false),
        (of_q(WITH, unread()), false),
        (of_q(WITH, text(OF_Q)), true),
    ];
    let there = [
        (of_q(WITH, text(WITH)), false),
        (of_q(WITH, unread()), false),
        (of_q(WITH, text(OF_Q)), true),
    ];
    let worlds = [
        ([HELD, OF_Q], true, &here[..]),
        ([ALONE, WITH], true, &there[..]),
        ([ALONE, WITH], false, &there[..]),
    ];
    for (store, seen, others) in worlds {
        for ((other, cut), (shown, edited)) in others.iter().flat_map(|other| {
            [
                (HELD, vec![]),
                (
                    "page block:p1\n1 {l}\ntwo {x}\n>below {c}",
                    vec![(&x, "two")],
                ),
                (
                    "page block:p1\n1 {l}\none {x}\n>under {c}",
                    vec![(&c, "under")],
                ),
                (
                    "page block:p1\n1 {l}\ntwo {x}\n>under {c}",
                    vec![(&x, "two"), (&c, "under")],
                ),
            ]
            .map(|edit| (other, edit))
        }) {
            let case = format!("{store:?}, seen {seen}, {other:?}, {shown:?}");
            let row = match seen {
                true => SlotRow {
                    pasted: BTreeSet::from([x.clone(), c.clone()]),
                    ..slot_row(HELD)
                },
                false => slot_row(ALONE),
            };
            let (writes, row, kept) = take(store, row, shown, other.as_ref());
            let (mut set, made) = news(&writes);
            let mut wanted: Vec<_> = (edited.iter())
                .map(|(id, new)| ((*id).clone(), new.to_string()))
                .collect();
            set.sort();
            wanted.sort();
            if *cut {
                assert_eq!((set, made.len()), (wanted, 0), "{case}");
                continue;
            }
            assert_eq!((set, kept), (vec![], 0), "{case}");
            let texts: Vec<_> = made.iter().map(|b| b.block.content.as_str()).collect();
            let new: Vec<_> = edited.iter().map(|(_, new)| *new).collect();
            assert_eq!(texts, new, "{case}");
            let own: Vec<_> = made.iter().map(|b| b.block.id.clone()).collect();
            assert!(!own.contains(&x) && !own.contains(&c), "{case}");
            if edited.len() == 1 && edited[0].0 == &x {
                let id = own[0].as_str().strip_prefix("block:").expect("a block");
                let copy = format!("page block:p1\n1 {{l}}\ntwo {{{id}}}");
                let page = store[0].replace(ALONE, &copy);
                let again = "page block:p1\n1 {l}\nthree {x}\n>below {c}";
                let (writes, _, _) = take([page.leak(), store[1]], row, again, other.as_ref());
                let wanted = vec![(own[0].clone(), "three".to_string())];
                assert_eq!(news(&writes), (wanted, vec![]), "{case}, again");
            }
        }
    }
}

fn writes_of(pages: &Pages) -> Vec<BlockWrite> {
    let applied = pages.world.applied.lock().expect("no panic");
    applied.iter().flat_map(|c| c.writes.clone()).collect()
}

/// The user cut `m` alone from q, and the file of q went with its record. `n`
/// stood below `m`: it is a line of q, and a new file that lacks it deletes it.
#[test]
fn a_line_below_a_pasted_one_goes_when_a_new_file_of_its_page_lacks_it() {
    const OF_Q: &str = "page block:q\ntwo {m}\n>under {n}";
    let n = EntityUri::block("n");
    for (name, new, wanted) in [
        ("no new file", None, Some("on q")),
        (
            "it lacks n",
            Some("page block:q\nother {w}"),
            Some("deleted"),
        ),
        ("it has n", Some("page block:q\nunder {n}"), Some("on q")),
    ] {
        let of_p1 = "page block:p1\none {l}";
        let disk = text("page block:p1\none {l}\ntwo {m}");
        let pages = Pages::new(disk, &[of_p1, OF_Q]);
        let own = synced(of_p1, None);
        let mut run = pages.world.job(Job::TakeIn(file()), Some(&own));
        run.ports.store = &pages;
        run.given.without_file = Arc::new(BTreeMap::from([(
            q(),
            NoFile {
                page: q(),
                why: WhyNoFile::GoneWithNews,
                base: synced(OF_Q, None).base,
                base_file: q_file(),
                lines: BTreeMap::new(),
                store: None,
                state: None,
            },
        )]));
        if let Some(new) = new {
            let files = &pages.world.other_files;
            (files.lock().expect("no panic")).insert(q_file(), text(new));
            let rows = BTreeSet::from([Row::OnDisk(q_file())]);
            // The net names the lines of the job and the pages without a file.
            let named = MarkedLines.ids_in(new).into_iter();
            let named = named.filter(|id| *id == q() || *id == n);
            run.given.holders = Arc::new(named.map(|id| (id, rows.clone())).collect());
        }
        now(run.finish()).after.expect("no failure");
        let applied = pages.world.applied.lock().expect("no panic");
        let mut of_n = (applied.iter().flat_map(|c| &c.writes)).filter_map(|w| match w {
            BlockWrite::Delete(id) if *id == n => Some("deleted"),
            BlockWrite::Move { block, place } if *block == n && place.parent == q() => Some("on q"),
            _ => None,
        });
        assert_eq!(of_n.next(), wanted, "{name}: {applied:?}");
    }
}

/// The user pasted `l` here, and the file of its page is not at its path. While
/// that file has a record, it can have a new name that no look found yet. All
/// cases, not drawn ones.
#[test]
fn a_pasted_line_waits_until_the_record_of_a_file_that_went_ended() {
    const OWN: &str = "page block:p1\ntwo {m}";
    const PASTED: &str = "page block:p1\ntwo {m}\none {l}";
    const Q: &str = "page block:q\none {l}\n>below {n}\nmore {k}";
    let other = |now| Other {
        base: Q,
        now,
        waits: None,
    };
    for (name, other, waits) in [
        ("it went", Some(other(gone())), true),
        (
            "it was cut there",
            Some(other(text("page block:q\nmore {k}"))),
            false,
        ),
        (
            "another page is there",
            Some(other(text("page block:z\nsix {k}"))),
            true,
        ),
        ("its record ended", None, false),
    ] {
        let pages = Pages::new(text(PASTED), &[OWN, Q]);
        let end = pages.run(Job::TakeIn(file()), &synced(OWN, None), other.as_ref());
        let applied = pages.world.applied.lock().expect("no panic");
        let l = EntityUri::block("l");
        let moved = (applied.iter().flat_map(|c| &c.writes))
            .any(|w| matches!(w, BlockWrite::Move { block, .. } if *block == l));
        let changes = &end.after.as_ref().expect("no failure").changes;
        let own = changes.iter().find_map(|c| match c {
            RecordChange::Record(record) if record.file == file() => Some(record),
            _ => None,
        });
        let new = own.expect("the text is taken in");
        assert_eq!(moved, !waits, "{name}: {applied:?}");
        assert_eq!(new.lines.contains_key(&l), waits, "{name}: {:?}", new.lines);
        let for_record = new.waits.iter().any(|w| w.row == Row::Record(q_file()));
        assert_eq!(for_record, waits, "{name}: {:?}", new.waits);
    }
}

/// The line `l` with the line `n` below it, in each state of `l`, for each text
/// of its old file, with and without a file of the page that it is now.
#[test]
fn a_save_into_the_old_file_of_a_line_that_is_a_page_now() {
    const REST: &str = "page block:p1\ntwo {m}";
    const PAGE: &str = "page block:l\nbelow {n}";
    let (l_file, l) = (
        FileKey::parse("l.org").expect("a path"),
        EntityUri::block("l"),
    );
    let written = Other {
        base: PAGE,
        now: text(PAGE),
        waits: None,
    };
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Now {
        Line,
        Page,
        Gone,
    }
    for (now, store) in [
        (Now::Line, vec![BASE]),
        (Now::Page, vec![REST, PAGE]),
        (Now::Gone, vec![REST]),
    ] {
        for (saved, edited, top) in [
            (BASE, false, None),
            ("page block:p1\none {l}\n>new {n}\ntwo {m}", true, None),
            ("page block:p1\none {l}\ntwo {m}", false, Some("n")),
            (REST, false, Some("l")),
        ] {
            for other in [None, Some(&written)] {
                let case = format!("{now:?} {saved:?} written: {}", other.is_some());
                let pages = Pages::new(text(saved), &store);
                let beside = (l_file.clone(), l.clone());
                let end = pages.run_beside(Job::TakeIn(file()), &synced(BASE, None), beside, other);
                let applied = pages.world.applied.lock().expect("no panic");
                let writes = || applied.iter().flat_map(|c| &c.writes);
                let deleted: Vec<&str> = (writes())
                    .filter_map(|w| match w {
                        BlockWrite::Delete(id) => Some(id.id()),
                        _ => None,
                    })
                    .collect();
                // "While a.outline STANDS and can show the text, it counts as a
                // file of p1. The lines do not leave the store"
                // (LEFTOVERSTANDS1987). "The exception stays only while b still
                // shows the LINE p1 (else a word that a person cuts BELOW p1
                // would come back)".
                let shows_l = top != Some("l");
                let goes = top.filter(|_| now == Now::Line && (other.is_none() || shows_l));
                assert_eq!(deleted, Vec::from_iter(goes), "{case}");
                // OLDORNEW1987: the old file cannot tell if the user saw the
                // word.
                let to_copy = edited && now == Now::Page;
                if to_copy {
                    assert_eq!(told(&end), [], "only the notice of the copy: {case}");
                    assert_eq!(end.kept.len(), 1, "{case}");
                } else if now == Now::Page {
                    assert_eq!(put_back(&end), Vec::from_iter(top), "{case}");
                }
                let set = writes()
                    .any(|w| matches!(w, BlockWrite::SetField { block, .. } if block.id() == "n"));
                assert_eq!(set, edited && now != Now::Gone, "{case}");
                if !edited && goes.is_none() {
                    assert_eq!(writes().count(), 0, "{case}");
                }
                let copies = Vec::from_iter(to_copy.then(|| PAGE.into()));
                assert_eq!(
                    *pages.world.copies.lock().expect("no panic"),
                    copies,
                    "{case}"
                );
                assert_eq!(end.kept.len(), copies.len(), "{case}");
            }
        }
    }
}

/// Holon can make a page of a line between the view of the store and the
/// change: a line below it is on that page then.
#[test]
fn a_deletion_expects_each_line_above_on_its_page() {
    let pages = Pages::new(text("page block:p1\none {l}\ntwo {m}"), &[BASE]);
    pages.run(Job::TakeIn(file()), &synced(BASE, None), None);
    let applied = pages.world.applied.lock().expect("no panic");
    let expects: Vec<&Expect> = applied
        .iter()
        .flat_map(|c| &c.expects)
        .map(|(_, e)| e)
        .collect();
    let l = &lines_of(BASE)[1];
    for wanted in [
        Expect::Place {
            block: l.block.id.clone(),
            place: l.place.clone(),
        },
        Expect::Field {
            block: l.block.id.clone(),
            field: holon_api::BlockWriteField::Tags,
            value: Some(holon_api::Value::Array(Vec::new())),
        },
    ] {
        assert!(expects.contains(&&wanted), "{wanted:?} in {expects:?}");
    }
}

/// [`Pages`] in a store that answers a question about a version alone.
struct GoesOn<'a> {
    pages: &'a Pages,
    has_it: bool,
    /// The store goes on just before the answer.
    goes_on: bool,
}

#[async_trait]
impl StorePort for GoesOn<'_> {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let alone = wants.known.is_some() && wants.pages.is_empty() && wants.lines.is_empty();
        if alone && self.goes_on {
            *self.pages.world.changes.lock().expect("no panic") += 1;
        }
        Ok(StoreView {
            older_than_known: alone && !self.has_it,
            ..self.pages.view(wants).await?
        })
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        self.pages.apply(change).await
    }

    async fn apply_decided(
        &self,
        _: &Wants,
        _: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        unimplemented!()
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        StorePort::save(self.pages, doc).await
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        unimplemented!()
    }
}

/// All cases, not drawn ones. The store shows the pasted line without the word
/// of its last sync: only a store that has that sync, and that did not go on
/// since the job looked at its text, overrules the word of the file.
#[test]
fn a_pasted_line_keeps_its_word_when_the_store_got_the_last_sync_after_the_look() {
    const OLD: &str = "page block:q\ntwo {m}\nthree word {x}";
    const WORD: &str = "three word";
    for (has_it, goes_on, known) in (0..8).map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0)) {
        let disk = text("page block:p1\none {l}\nthree word {x}");
        let store = ["page block:p1\none {l}", "page block:q\ntwo {m}\nthree {x}"];
        let pages = Pages::new(disk, &store);
        let of_q = FileRecord {
            file: q_file(),
            page: q(),
            store: known.then(|| StoreVersion("of q".into())),
            ..synced(OLD, None)
        };
        let asked = GoesOn {
            pages: &pages,
            has_it,
            goes_on,
        };
        let cut = text("page block:q\ntwo {m}");
        let beside = (q_file(), &cut, Some(of_q), MarkedLines.ids_in(OLD));
        let own = synced("page block:p1\none {l}", None);
        let end = pages.run_in(&asked, Job::TakeIn(file()), &own, Some(beside));
        end.after.expect("no failure");
        let x = EntityUri::block("x");
        let writes = writes_of(&pages);
        let word = writes.iter().any(|w| {
            matches!(w, BlockWrite::SetField { block, value: Some(holon_api::Value::String(v)), .. }
                if *block == x && v == WORD)
        });
        assert_eq!(
            word,
            !known || !has_it || goes_on,
            "has it {has_it}, goes on {goes_on}, known {known}: {writes:?}"
        );
    }
}
