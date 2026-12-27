//! The page of a file was deleted in Holon.

use proptest::prelude::*;

use super::*;
use crate::record::LineMark;

const LINES: [&str; 3] = ["one", "two", "three"];

/// As [`PlainLines`], and it says that no line has an id: the id of a line is
/// only its place, so an exchange of two lines makes no new line.
struct LinesWithoutIds;

impl Format for LinesWithoutIds {
    fn version(&self) -> FormatVersion {
        PlainLines.version()
    }

    fn writes(&self, file: &FileKey) -> bool {
        PlainLines.writes(file)
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        let mut parsed = PlainLines.parse(file, text)?;
        parsed.without_id = (parsed.blocks[1..].iter())
            .map(|b| b.block.id.clone())
            .collect();
        Ok(parsed)
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        PlainLines.render(file, blocks)
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        PlainLines.ids_in(text)
    }

    fn follows(&self, file: &FileKey, text: &str) -> Follows {
        PlainLines.follows(file, text)
    }

    fn is_layout(&self, property: &str) -> bool {
        PlainLines.is_layout(property)
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        PlainLines.page_file(titles)
    }

    fn collision_key(&self, file: &FileKey) -> String {
        PlainLines.collision_key(file)
    }

    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        PlainLines.shipped(page)
    }
}

/// Leaked, because the pages of [`World`] are static.
fn joined(lines: &[&str]) -> &'static str {
    lines.join("\n").leak()
}

fn page_text(lines: &str) -> String {
    format!("page block:p1\n{lines}")
}

/// What the user did to the file since the last sync.
#[derive(Debug, Clone)]
enum Edit {
    Nothing,
    Change(usize),
    Add,
    Remove(usize),
    Swap,
}

fn edited(lines: &[&'static str], edit: &Edit) -> Vec<&'static str> {
    let mut out = lines.to_vec();
    let last = out.len() - 1;
    match edit {
        Edit::Nothing => {}
        Edit::Change(at) => out[at % lines.len()] = "changed",
        Edit::Add => out.push("added"),
        Edit::Remove(at) => {
            out.remove(at % lines.len());
        }
        Edit::Swap => out.swap(0, last),
    }
    out
}

fn has_new_word(edit: &Edit) -> bool {
    matches!(edit, Edit::Change(_) | Edit::Add)
}

fn edit() -> impl Strategy<Value = Edit> {
    prop_oneof![
        3 => Just(Edit::Nothing),
        1 => (0..3usize).prop_map(Edit::Change),
        1 => Just(Edit::Add),
        1 => (0..3usize).prop_map(Edit::Remove),
        1 => Just(Edit::Swap),
    ]
}

/// Why the store shows no page.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Store {
    Deleted,
    Older,
    Damaged,
    PageNotLoaded,
    LineNotLoaded,
    LineBelowNoPage,
}

fn store() -> impl Strategy<Value = Store> {
    prop_oneof![
        4 => Just(Store::Deleted),
        1 => Just(Store::Older),
        1 => Just(Store::Damaged),
        1 => Just(Store::PageNotLoaded),
        1 => Just(Store::LineNotLoaded),
        1 => Just(Store::LineBelowNoPage),
    ]
}

fn without_page(disk: DiskSeen, store: Store) -> World {
    World {
        older: store == Store::Older,
        damaged: store == Store::Damaged,
        lacking: match store {
            Store::Deleted | Store::Older | Store::Damaged => None,
            Store::PageNotLoaded => Some(|id| match *id == p1() {
                true => LineNow::NotLoaded,
                false => LineNow::Deleted,
            }),
            Store::LineNotLoaded => Some(|id| match *id == EntityUri::block("l") {
                true => LineNow::NotLoaded,
                false => LineNow::Deleted,
            }),
            Store::LineBelowNoPage => Some(|id| match *id == EntityUri::block("l") {
                true => LineNow::NotReachable(Box::new(blocks(&p1(), "one")[1].clone())),
                false => LineNow::Deleted,
            }),
        },
        lands: Some(0),
        ..World::new(disk, &[])
    }
}

fn plan_of(world: &World, job: Job, record: &FileRecord) -> Plan {
    now(world.job(job, Some(record)).read())
        .expect("a plan")
        .plan
}

/// The lines that the plan makes, below the page that it makes first.
fn made(plan: &Plan) -> Option<Vec<String>> {
    let Act::Store(change) = &plan.act else {
        return None;
    };
    let mut made = change.writes.iter().map(|w| match w {
        BlockWrite::Create { block, .. } => block.block.clone(),
        other => panic!("{other:?}"),
    });
    assert_eq!(made.next().map(|b| b.id), Some(p1()), "{change:?}");
    Some(made.map(|b| b.content).collect())
}

fn life() -> LineNote {
    LineNote::Overruled {
        line: p1(),
        what: Overruled::Life,
    }
}

fn on_disk(world: &World) -> DiskSeen {
    world.disk.lock().expect("no panic").clone()
}

/// The record that a write saved, and whether it tells that the page has its
/// file again.
fn record_and_page_put_back(end: &JobEnd) -> (FileRecord, bool) {
    let put_back = |n: &LineNote| matches!(n, LineNote::PutBack { line, .. } if *line == p1());
    let after = end.after.as_ref().expect("no failure");
    match &after.changes[..] {
        [RecordChange::Record(record)] => ((**record).clone(), false),
        [RecordChange::Record(record), RecordChange::Notes(notes)]
            if notes.iter().all(put_back) =>
        {
            ((**record).clone(), true)
        }
        _ => panic!("{end:?}"),
    }
}

fn saved(world: &World) -> Vec<RecordChange> {
    std::mem::take(&mut *world.saved.lock().expect("no panic"))
}

/// The saved record after these changes; `None`: it ended.
fn after(record: Option<FileRecord>, changes: &[RecordChange]) -> Option<FileRecord> {
    changes.iter().fold(record, |record, change| match change {
        RecordChange::Record(new) => Some((**new).clone()),
        RecordChange::End { file: ended, page } => {
            assert_eq!(*ended, file());
            record.filter(|r| r.page != *page)
        }
        RecordChange::Mark { text, .. } => record.map(|r| FileRecord {
            being_taken_in: Some(*text),
            ..r
        }),
        _ => record,
    })
}

/// The job that the net starts next: a text that is not the one of the last
/// sync, or beside an open write, is taken in before the page is written.
fn next_job(world: &World, record: &FileRecord) -> Job {
    let news = shown_text(&on_disk(world)).is_some_and(|s| {
        record.open_write.is_some()
            || record.being_taken_in.is_some()
            || !matches!(&record.base, Base::Known { text, .. } if *text == s.text)
    });
    if news {
        Job::TakeIn(file())
    } else {
        Job::WriteOut(p1())
    }
}

/// Runs jobs until the record ended, a job changes the store, or nothing moves.
fn to_rest(world: &World, mut record: Option<FileRecord>) -> Option<FileRecord> {
    for _ in 0..6 {
        let Some(before) = record.clone() else {
            break;
        };
        let end = world.run(next_job(world, &before), Some(&before));
        record = after(record, &saved(world));
        if let Some(done) = &end.after {
            record = after(record, &done.changes);
        }
        if world.calls.lock().expect("no panic").contains(&"apply") || record == Some(before) {
            break;
        }
    }
    record
}

proptest! {
    #[test]
    fn a_file_goes_with_its_deleted_page_only_when_holon_saw_all_of_it(
        count in 1..=3usize,
        edit in edit(),
        store in store(),
        stood in any::<bool>(),
    ) {
        let lines = &LINES[..count];
        let shows = edited(lines, &edit);
        // The question about an emptied file is asked first.
        prop_assume!(!shows.is_empty());
        let base = page_text(joined(lines));
        let shown_now = page_text(joined(&shows));
        let changed = shows != lines;
        let record = synced(&base, None);
        let mut world = without_page(text(&shown_now), store);
        world.stood = stood.then(p1).into_iter().collect();
        let write = plan_of(&world, Job::WriteOut(p1()), &record);
        let removal = Act::File(FileChange::Remove {
            path: file(),
            expect: shown(&shown_now),
        });
        let goes = store == Store::Deleted && !changed;
        prop_assert_eq!(&write.act, &if goes { removal } else { Act::Nothing });
        prop_assert_eq!(write.marks.ends, goes);
        // A line that the store still holds is made by no take-in.
        prop_assume!(!changed || !matches!(store, Store::LineNotLoaded | Store::LineBelowNoPage));
        let take = plan_of(&world, Job::TakeIn(file()), &record);
        let comes_back = match store {
            Store::Damaged | Store::PageNotLoaded => false,
            // The file can have what this store never had.
            Store::Older => true,
            _ => changed,
        };
        let all: Vec<String> = shows.iter().map(ToString::to_string).collect();
        prop_assert_eq!(made(&take), comes_back.then_some(all));
        let told = comes_back && (store != Store::Older || stood);
        prop_assert_eq!(&take.notes, &Vec::from_iter(told.then(life)));
        if matches!(store, Store::Damaged | Store::PageNotLoaded | Store::Older) {
            world.lands = None;
            let left = to_rest(&world, Some(record));
            prop_assert!(left.is_some());
            prop_assert_eq!(on_disk(&world), text(&shown_now));
        }
    }

    #[test]
    fn a_stop_or_a_bad_end_of_a_removal_neither_loses_a_text_nor_makes_the_file_again(
        count in 1..=3usize,
        stop in proptest::option::of(1..=5usize),
        end in 0..6usize,
        store_goes_back in any::<bool>(),
    ) {
        let lines = &LINES[..count];
        let base = page_text(joined(lines));
        let news = page_text("news");
        let record = synced(&base, None);
        let mut world = World {
            time_for: stop,
            now_is_open: end == 1,
            after_removal: (end == 2).then(|| text(&news)),
            renamed_away: end == 5,
            no_removal: match end {
                3 => Some(Failure::Now(Reason("in use".into()))),
                4 => Some(Failure::Never(Reason("read-only".into()))),
                _ => None,
            },
            ..without_page(text(&base), Store::Deleted)
        };
        let ended = world.run(Job::WriteOut(p1()), Some(&record));
        let calls = world.calls.lock().expect("no panic").clone();
        if let Some(removed) = calls.iter().position(|c| *c == "remove") {
            prop_assert_eq!(&calls[..removed], ["save", "slot", "record"]);
        }
        // A stop: what the job tells the net is lost, too.
        let mut left = after(Some(record), &saved(&world));
        if stop.is_none() {
            left = after(left, &ended.after.expect("no failure").changes);
            let left = left.as_ref().expect("nothing proves that no other file has the page");
            prop_assert_eq!(left.open_write.is_some(), !matches!(end, 3 | 4));
            prop_assert_eq!(left.refusal.is_some(), end == 4);
        }
        world.time_for = None;
        world.gave_up = Arc::default();
        world.no_removal = None;
        world.now_is_open = false;
        world.after_removal = None;
        // Without a store that knows the deletion only a file that is gone
        // already ends the record.
        world.older = store_goes_back;
        world.alone = true;
        world.calls.lock().expect("no panic").clear();
        let before = on_disk(&world);
        let left = to_rest(&world, left);
        let calls = world.calls.lock().expect("no panic").clone();
        prop_assert!(!calls.contains(&"change"), "{:?}", calls);
        if before == text(&news) {
            prop_assert!(calls.contains(&"apply"), "{:?}", calls);
            prop_assert_eq!(on_disk(&world), text(&news));
        } else if before == text(&base) && store_goes_back {
            prop_assert_eq!(on_disk(&world), text(&base));
        } else {
            prop_assert_eq!(left, None);
            prop_assert_eq!(on_disk(&world), gone());
        }
    }

    /// `open`: the write that was open when the file went.
    #[test]
    fn a_page_that_comes_back_after_its_file_went_is_written_again(
        count in 1..=3usize,
        open in 0..4usize,
        before_the_end in any::<bool>(),
    ) {
        let lines = joined(&LINES[..count]);
        let base = page_text(lines);
        let change = match open {
            0 => None,
            1 => Some(FileChange::Remove { path: file(), expect: shown(&base) }),
            2 => Some(FileChange::New { path: file(), text: base.as_str().into() }),
            _ => Some(FileChange::Exchange {
                path: file(),
                expect: shown(&base),
                text: page_text("newer").into(),
            }),
        };
        // The user removed the file of a page that stands: another job.
        prop_assume!(open != 0 || !before_the_end);
        let record = FileRecord {
            open_write: change.map(|change| OpenWrite {
                change,
                ..exchange(&base, "")
            }),
            ..synced(&base, None)
        };
        let mut world = World {
            alone: true,
            ..without_page(gone(), Store::Deleted)
        };
        let left = if before_the_end {
            Some(record)
        } else {
            to_rest(&world, Some(record))
        };
        prop_assert_eq!(left.is_some(), before_the_end);
        prop_assert_eq!(on_disk(&world), gone());
        world.pages.insert(p1(), lines);
        let end = world.run(Job::WriteOut(p1()), left.as_ref());
        prop_assert_eq!(on_disk(&world), text(&base));
        let (left, told) = record_and_page_put_back(&end);
        prop_assert_eq!(left.open_write, None);
        // An open write of a text makes the deleted file again, which is told.
        // An open removal wanted the file gone, too.
        prop_assert_eq!(told, before_the_end && open != 1);
        prop_assert!(end.kept.is_empty());
    }

    /// The first job that sees both gone has no proof that no other file has
    /// the page. `refused`: the file had a text that was refused.
    #[test]
    fn a_page_that_comes_back_before_the_proof_is_written_again(
        count in 1..=3usize,
        take_in in any::<bool>(),
        refused in any::<bool>(),
        comes_back in any::<bool>(),
    ) {
        let lines = joined(&LINES[..count]);
        let base = page_text(lines);
        let mut record = FileRecord {
            base: Base::Known {
                text: base.as_str().into(),
                stamp: Some(shown(&base).stamp),
            },
            ..synced(&base, None)
        };
        if refused {
            let world = without_page(text(&page_text("")), Store::Deleted);
            record = new_record(&world.run(Job::TakeIn(file()), Some(&record)));
            prop_assert!(record.refusal.is_some());
        }
        let mut world = without_page(gone(), Store::Deleted);
        let job = if take_in { Job::TakeIn(file()) } else { Job::WriteOut(p1()) };
        let end = world.run(job, Some(&record));
        let left = after(Some(record), &end.after.expect("no failure").changes);
        let left = left.expect("no listing proved it");
        prop_assert_eq!(
            left.open_write.as_ref().map(|open| &open.change),
            Some(&FileChange::Remove { path: file(), expect: shown(&base) })
        );
        prop_assert_eq!(&left.refusal, &None);
        prop_assert!(!world.calls.lock().expect("no panic").contains(&"change"));
        // The next jobs before the proof leave it so.
        prop_assert_eq!(to_rest(&world, Some(left.clone())), Some(left.clone()));
        world.alone = true;
        if comes_back {
            world.pages.insert(p1(), lines);
            let end = world.run(Job::WriteOut(p1()), Some(&left));
            prop_assert_eq!(on_disk(&world), text(&base));
            let (left, told) = record_and_page_put_back(&end);
            prop_assert_eq!(left.open_write, None);
            prop_assert!(!told);
        } else {
            prop_assert_eq!(to_rest(&world, Some(left)), None);
            prop_assert_eq!(on_disk(&world), gone());
        }
    }

    #[test]
    fn a_discarded_edit_of_a_deleted_page_goes_to_a_copy_and_stays_discarded(
        count in 1..=3usize,
        stop in proptest::option::of(1..=5usize),
    ) {
        let base = page_text(joined(&LINES[..count]));
        let emptied = page_text("");
        let mut world = without_page(text(&emptied), Store::Deleted);
        let refused = new_record(&world.run(Job::TakeIn(file()), Some(&synced(&base, None))));
        prop_assert_eq!(refused.refusal.as_ref().map(|r| &r.cause), Some(&Cause::Emptied));
        saved(&world);
        world.calls.lock().expect("no panic").clear();
        world.time_for = stop;
        let end = world.run(rewrite(&refused), Some(&refused));
        let opened = saved(&world);
        let calls = world.calls.lock().expect("no panic").clone();
        prop_assert_eq!(calls.first(), Some(&"keep"));
        world.time_for = None;
        world.gave_up = Arc::default();
        let mut left = after(Some(refused), &opened);
        if stop.is_none() {
            left = after(left, &end.after.expect("no failure").changes);
        }
        if (opened.iter()).all(|change| matches!(change, RecordChange::Kept(_))) {
            // The question stands.
            prop_assert!(left.is_some_and(|r| r.refusal.is_some()));
        } else {
            world.alone = true;
            prop_assert_eq!(to_rest(&world, left), None);
            prop_assert_eq!(on_disk(&world), gone());
        }
    }
}

// Example, not a PBT: one kind of open write, cut at each place.
#[test]
fn a_first_part_of_holons_text_goes_with_its_deleted_page() {
    let new = page_text("one\ntwo");
    for at in page_text("").len()..new.len() {
        let record = FileRecord {
            open_write: Some(exchange(&page_text("before"), &new)),
            ..synced(&page_text("before"), None)
        };
        for disk in [text(&new[..at]), DiskSeen::CutInLetter(shown(&new[..at]))] {
            let world = World {
                alone: true,
                ..without_page(disk.clone(), Store::Deleted)
            };
            assert_eq!(to_rest(&world, Some(record.clone())), None, "{disk:?}");
            assert_eq!(on_disk(&world), gone(), "{disk:?}");
        }
    }
}

proptest! {
    #[test]
    fn a_file_that_holon_only_reads_stays_with_a_notice_and_an_edit_brings_its_page_back(
        count in 1..=3usize,
        edit in edit(),
    ) {
        let lines = &LINES[..count];
        let shows = edited(lines, &edit);
        prop_assume!(!shows.is_empty());
        let base = page_text(joined(lines));
        let shown_now = page_text(joined(&shows));
        let mut world = World {
            format: &OnlyRead,
            lands: None,
            ..without_page(text(&base), Store::Deleted)
        };
        let record = synced(&base, None);
        let end = world.run(Job::WriteOut(p1()), Some(&record));
        let left = new_record(&end);
        let why = left.refusal.as_ref().map(|r| &r.cause);
        let told = matches!(why, Some(Cause::NoPath(why)) if why.0.contains(file().as_str()));
        prop_assert!(told, "{:?}", end);
        prop_assert_eq!(&left.base, &record.base);
        prop_assert_eq!(on_disk(&world), text(&base));
        world.disk = std::sync::Mutex::new(text(&shown_now));
        let take = plan_of(&world, Job::TakeIn(file()), &left);
        let all: Vec<String> = shows.iter().map(ToString::to_string).collect();
        let changed = shows != lines;
        prop_assert_eq!(made(&take), changed.then_some(all));
        prop_assert_eq!(&take.notes, &Vec::from_iter(changed.then(life)));
    }
}

proptest! {
    #[test]
    fn an_edit_in_a_slot_of_a_deleted_page_goes_to_a_copy(
        count in 1..=3usize,
        edit in edit(),
    ) {
        let lines = &LINES[..count];
        let shows = edited(lines, &edit);
        prop_assume!(!shows.is_empty());
        let base = page_text(joined(lines));
        let world = World {
            format: &LinesWithoutIds,
            slot: Some((slot_row(&base), page_text(joined(&shows)).leak())),
            ..without_page(text(&base), Store::Deleted)
        };
        let job = Job::TakeSlot(SlotName("slot".into()));
        let plan = plan_of(&world, job, &synced(&base, None));
        let in_slot = page_text(joined(&shows));
        let kept = has_new_word(&edit).then_some(&*in_slot);
        prop_assert_eq!(&plan.act, &Act::Nothing);
        prop_assert_eq!(&plan.notes, &[]);
        prop_assert_eq!(copies(&plan), Vec::from_iter(kept));
    }
}

// Example, not a PBT: the page without lines is the one input for which only
// the page itself tells that the store is older.
#[test]
fn an_older_store_does_not_remove_the_file_of_a_page_without_lines() {
    let base = page_text("");
    for (store, goes) in [(Store::Older, false), (Store::Deleted, true)] {
        let world = without_page(text(&base), store);
        let plan = plan_of(&world, Job::WriteOut(p1()), &synced(&base, None));
        assert_eq!(plan.marks.ends, goes, "{store:?}");
        assert_eq!(plan.act != Act::Nothing, goes, "{store:?}");
    }
}

/// The disk refused the first write of a page, then the page was deleted. Its
/// record and its notice go too: no file and no text is left.
#[test]
fn a_page_without_a_file_leaves_no_record_when_it_is_deleted() {
    for store in [Store::Deleted, Store::Older] {
        for job in [Job::WriteOut(p1()), Job::TakeIn(file())] {
            let record = FileRecord {
                base: Base::None,
                refusal: Some(crate::record::Refusal {
                    cause: Cause::DiskRefuses(Reason("no right".into())),
                    saw: None,
                    names: BTreeSet::new(),
                    page: None,
                }),
                ..synced("", None)
            };
            let world = without_page(gone(), store);
            let end = world.run(job.clone(), Some(&record));
            let changes = end.after.map_or_else(Vec::new, |a| a.changes);
            let left = after(after(Some(record), &saved(&world)), &changes);
            assert_eq!(left, None, "{store:?}, {job:?}");
        }
    }
}

fn slot_plan(world: &World) -> Plan {
    let job = Job::TakeSlot(SlotName("slot".into()));
    now(world.job(job, None).read()).expect("a plan").plan
}

fn decided_row(world: &World) -> Option<SlotRow> {
    let end = world.run(Job::TakeSlot(SlotName("slot".into())), None);
    match &end.after.expect("an end").changes[..] {
        [] => None,
        [RecordChange::Slot(row)] | [RecordChange::Notes(_), RecordChange::Slot(row)] => {
            Some(row.clone())
        }
        other => panic!("{other:?}"),
    }
}

// All cases, not drawn ones: whose text the job reads in the slot.
#[test]
fn a_take_in_of_a_slot_saves_the_page_of_its_text() {
    let other = EntityUri::block("p2");
    for (in_slot, holds) in [
        (page_text("one more"), crate::record::Holds::Own),
        (
            "page block:p2\none more".to_string(),
            crate::record::Holds::Other(other),
        ),
    ] {
        let world = World {
            slot: Some((slot_row(&page_text("one")), in_slot.leak())),
            ..without_page(gone(), Store::Deleted)
        };
        let row = decided_row(&world).expect("the job decided the text");
        assert_eq!(row.holds, holds);
    }
}

// All cases, not drawn ones: each edit of a page with up to three lines, for
// each reason why the store shows no page.
#[test]
fn the_text_of_a_removed_file_goes_to_a_copy_when_the_store_lacks_the_page() {
    let mut edits = vec![Edit::Nothing, Edit::Add, Edit::Swap];
    edits.extend((0..3).flat_map(|at| [Edit::Change(at), Edit::Remove(at)]));
    for count in 1..=3 {
        for edit in &edits {
            for store in [
                Store::Deleted,
                Store::Older,
                Store::Damaged,
                Store::PageNotLoaded,
                Store::LineNotLoaded,
                Store::LineBelowNoPage,
            ] {
                let lines = &LINES[..count];
                let base = page_text(joined(lines));
                let in_slot: &str = page_text(joined(&edited(lines, edit))).leak();
                let case = format!("{store:?}, {in_slot:?} over {base:?}");
                let world = World {
                    format: &LinesWithoutIds,
                    slot: Some((slot_row(&base), in_slot)),
                    ..without_page(gone(), store)
                };
                let waits = matches!(store, Store::Damaged | Store::PageNotLoaded);
                let kept = !waits && has_new_word(edit);
                let plan = slot_plan(&world);
                assert_eq!(plan.act, Act::Nothing, "{case}");
                assert_eq!(plan.notes, [], "{case}");
                assert_eq!(
                    copies(&plan),
                    Vec::from_iter(kept.then_some(in_slot)),
                    "{case}"
                );
                let row = decided_row(&world);
                assert_eq!(row.is_none(), waits, "{case}");
                if let Some(row) = row {
                    assert_eq!(row.decided.1, TextHash::of(in_slot), "{case}");
                    assert_eq!(row.old, slot_row(&base).old, "{case}");
                    let (stamp, hash) = row.decided;
                    let saved_again = Stamp {
                        modified_ns: stamp.modified_ns + 1,
                        ..stamp
                    };
                    for (last_sync, unwanted) in [
                        ((stamp, hash), true),
                        ((saved_again, hash), false),
                        ((stamp, TextHash::of("another text")), false),
                    ] {
                        let world = World {
                            format: &LinesWithoutIds,
                            slot: Some((slot_row(&base), in_slot)),
                            unwanted: BTreeMap::from([(EntityUri::block("p2"), last_sync)]),
                            ..without_page(gone(), store)
                        };
                        assert_eq!(
                            copies(&slot_plan(&world)),
                            Vec::from_iter((kept && !unwanted).then_some(in_slot)),
                            "{case}, {last_sync:?}"
                        );
                    }
                }
            }
        }
    }
}

// All cases, not drawn ones: each reason why the store shows no page, with and
// without a line that only the file has.
#[test]
fn the_last_sync_of_a_page_is_unwanted_only_after_its_deletion_in_holon() {
    let base = page_text("one");
    let of_file = Stamp {
        modified_ns: 7,
        ..slot_row(&base).decided.0
    };
    let waits = LineMark::Waits {
        was: None,
        left: None,
        with_file: false,
        original: None,
    };
    for store in [
        Store::Deleted,
        Store::Older,
        Store::Damaged,
        Store::PageNotLoaded,
        Store::LineNotLoaded,
        Store::LineBelowNoPage,
    ] {
        for marks in [
            BTreeMap::new(),
            BTreeMap::from([(EntityUri::block("l"), waits.clone())]),
        ] {
            let case = format!("{store:?}, {marks:?}");
            let last_sync = store == Store::Deleted && marks.is_empty();
            let record = FileRecord {
                base: Base::Known {
                    text: base.as_str().into(),
                    stamp: Some(of_file),
                },
                lines: marks,
                ..synced(&base, None)
            };
            let world = without_page(gone(), store);
            for job in [Job::WriteOut(p1()), Job::TakeIn(file())] {
                let case = format!("{case}, {job:?}");
                let end = world.run(job, Some(&record));
                assert_eq!(
                    end.after.and_then(|after| after.unwanted),
                    last_sync.then(|| (p1(), (of_file, TextHash::of(&base)))),
                    "{case}"
                );
            }
        }
    }
}

// All cases, not drawn ones: what the program did to the text, how the text
// names its page, what Holon did to the page that is back, and whether another
// file has the page.
#[test]
fn the_text_of_a_removed_file_goes_into_its_page_that_is_back() {
    const OLD: &str = "page block:p1\n1 {l}\n2 {m}";
    for (lines, written) in [
        ("1 {l}\n2 {m}", None),
        ("1 {l}\n5 {m}", Some("5")),
        ("1 {l}\n2 {m}\n7 {k}", Some("7")),
        ("2 {m}", None),
    ] {
        for head in ["page block:p1", "page", "page block:other"] {
            for (in_store, alone) in [
                ("1\n2", true),
                ("1\n2", false),
                ("9\n2", true),
                ("9\n2", false),
                ("1", true),
                ("1", false),
            ] {
                let in_slot: &str = format!("{head}\n{lines}").leak();
                let case = format!("{in_slot:?}, the store has {in_store:?}, {alone}");
                let world = World {
                    format: &MarkedLines,
                    lands: Some(0),
                    look: Some(in_slot),
                    alone,
                    slot: Some((slot_row(OLD), in_slot)),
                    ..World::new(gone(), &[(p1(), in_store)])
                };
                let plan = slot_plan(&world);
                let other = head == "page block:other" || (head == "page" && !alone);
                assert_eq!(
                    copies(&plan),
                    Vec::from_iter(other.then_some(in_slot)),
                    "{case}"
                );
                let writes = match &plan.act {
                    Act::Store(change) => &change.writes[..],
                    _ => &[],
                };
                let written = written.filter(|_| !other);
                match writes {
                    [] => assert_eq!(written, None, "{case}"),
                    [BlockWrite::Create { block, .. }] => {
                        assert_eq!(Some(&*block.block.content), written, "{case}");
                        assert_eq!(block.block.parent_id, p1(), "{case}");
                    }
                    [BlockWrite::SetField { value, .. }] => {
                        let word = written.map(|w| holon_api::Value::String(w.into()));
                        assert_eq!(*value, word, "{case}");
                    }
                    more => panic!("{case}: {more:?}"),
                }
                let row = decided_row(&world).expect("a decided text");
                assert_eq!(row.decided.1, TextHash::of(in_slot), "{case}");
                let saved = saved(&world);
                assert_eq!(saved.len(), usize::from(other), "{case}: {saved:?}");
                let is_copy = |change: &RecordChange| matches!(change, RecordChange::Kept(_));
                assert!(
                    saved.iter().all(is_copy),
                    "no record can have a mark: {case}"
                );
            }
        }
    }
}

// All cases, not drawn ones: whose slot stands, whether the store has the
// page, and whether an earlier text of the file was refused.
#[test]
fn a_file_that_makes_its_removed_page_again_leaves_a_note() {
    let on_disk = page_text("one");
    let refused = FileRecord {
        base: Base::None,
        store: None,
        ..synced("", None)
    };
    for (slot_of, own) in [(None, false), (Some("other"), false), (Some("p1"), true)] {
        for in_store in [false, true] {
            for record in [None, Some(&refused)] {
                let pages: &[_] = if in_store { &[(p1(), "one")] } else { &[] };
                let world = World {
                    removed: slot_of.map(EntityUri::block).into_iter().collect(),
                    ..World::new(text(&on_disk), pages)
                };
                let plan = now(world.job(Job::TakeIn(file()), record).read())
                    .expect("a plan")
                    .plan;
                let case = format!("slot of {slot_of:?}, in store {in_store}, {record:?}");
                let all = (!in_store).then(|| vec!["one".to_string()]);
                assert_eq!(made(&plan), all, "{case}");
                let note = (own && !in_store).then(life);
                assert_eq!(plan.notes, Vec::from_iter(note), "{case}");
            }
        }
    }
}

// All cases, not drawn ones. A store that is asked without a known version says
// only that it does not hold the page.
#[test]
fn a_page_of_a_record_without_a_store_version_leaves_a_note_when_its_file_brings_it_back() {
    let on_disk = page_text("one");
    let from_the_older_app = FileRecord {
        store: None,
        ..synced(&on_disk, None)
    };
    let never_in_sync = FileRecord {
        base: Base::None,
        ..from_the_older_app.clone()
    };
    for (record, named) in [
        (None, false),
        (Some(&never_in_sync), false),
        (Some(&from_the_older_app), true),
    ] {
        for in_store in [false, true] {
            for edited in [false, true] {
                let now_on_disk = page_text(if edited { "one\ntwo" } else { "one" });
                let pages: &[_] = if in_store { &[(p1(), "one")] } else { &[] };
                let world = World {
                    lacking: (!in_store).then_some(|_: &LineId| LineNow::NotHeld),
                    ..World::new(text(&now_on_disk), pages)
                };
                let plan = now(world.job(Job::TakeIn(file()), record).read())
                    .expect("a plan")
                    .plan;
                let case = format!("in store {in_store}, edited {edited}, {record:?}");
                if !in_store {
                    assert!(made(&plan).is_some(), "{case}");
                }
                let note = (named && !in_store).then(life);
                let of_the_page = plan.notes.iter().filter(|n| **n == life());
                assert_eq!(Vec::from_iter(of_the_page), Vec::from_iter(&note), "{case}");
            }
        }
    }
}

// All cases, not drawn ones: each reason why the store shows no page, each
// write that can be open, and each job that finds the file gone.
#[test]
fn the_record_of_a_deleted_page_ends_only_when_no_other_file_can_have_it() {
    for (store, ends) in [
        (Store::Deleted, true),
        (Store::Older, false),
        (Store::Damaged, false),
        (Store::PageNotLoaded, false),
    ] {
        for alone in [false, true] {
            let base = page_text("one");
            let change = [
                None,
                Some(FileChange::Remove {
                    path: file(),
                    expect: shown(&base),
                }),
                Some(FileChange::Exchange {
                    path: file(),
                    expect: shown(&base),
                    text: page_text("newer").into(),
                }),
            ];
            for change in change {
                // The net starts the job about a lost page only with the proof,
                // and with no open write.
                let lost = (alone && change.is_none()).then(|| Job::PageLost(p1()));
                let record = FileRecord {
                    open_write: change.map(|change| OpenWrite {
                        change,
                        ..exchange(&base, "")
                    }),
                    ..synced(&base, None)
                };
                for job in [Job::TakeIn(file()), Job::WriteOut(p1())]
                    .into_iter()
                    .chain(lost)
                {
                    let world = World {
                        alone,
                        ..without_page(gone(), store)
                    };
                    // An older store ends in a copy, by a test of its own.
                    if store == Store::Older && matches!(job, Job::PageLost(_)) {
                        continue;
                    }
                    let removing = matches!(
                        &record.open_write,
                        Some(w) if matches!(w.change, FileChange::Remove { .. })
                    );
                    let ends = ends || store == Store::Older && removing;
                    let case = format!("{store:?}, {alone}, {job:?}, {record:?}");
                    let row = store == Store::Deleted && !matches!(job, Job::PageLost(_));
                    let end = world.run(job, Some(&record));
                    if store == Store::Older && record.open_write.is_some() && !removing {
                        continue;
                    }
                    assert_eq!(end.kept, [], "{case}");
                    let ended = RecordChange::End {
                        file: file(),
                        page: p1(),
                    };
                    let deleted = RecordChange::Hidden(crate::record::Hidden {
                        moved_off: Vec::new(),
                        back: false,
                        line: EntityUri::block("l"),
                        fields: Vec::new(),
                        at: WallTime(1),
                    });
                    let mut want = vec![ended];
                    want.extend(row.then_some(deleted));
                    want.retain(|_| ends && alone);
                    assert_eq!(end.after.expect("an end").changes, want, "{case}");
                }
            }
        }
    }
}

// All cases, not drawn ones: if the refusal is about a text, and if the store
// has the page.
#[test]
fn a_refused_file_that_is_gone_leaves_no_record() {
    for of_a_text in [true, false] {
        for in_store in [true, false] {
            let case = format!("of a text {of_a_text}, in store {in_store}");
            let pages: &[_] = if in_store { &[(p1(), "one")] } else { &[] };
            let cause = if of_a_text {
                Cause::NoPage(Reason("a bad line".into()))
            } else {
                Cause::DiskRefuses(Reason("read only".into()))
            };
            let refused = FileRecord {
                base: Base::None,
                store: None,
                refusal: Some(crate::record::Refusal {
                    cause,
                    saw: of_a_text.then(|| TextHash::of("a bad text")),
                    names: Default::default(),
                    page: None,
                }),
                ..synced("", None)
            };
            let end = World::new(gone(), pages).run(Job::TakeIn(file()), Some(&refused));
            let ended = RecordChange::End {
                file: file(),
                page: p1(),
            };
            let changes = end.after.expect("an end").changes;
            // Without its page the write that the disk refused is owed no more.
            let ends = of_a_text || !in_store;
            assert_eq!(changes, Vec::from_iter(ends.then_some(ended)), "{case}");
            assert_eq!(end.kept, [], "{case}");
        }
    }
}

// Example, not a PBT: one state of the disk. The net starts this job only for a
// page that was never told as one without a file.
#[test]
fn a_page_gets_its_first_file_after_a_refused_file_went() {
    let refused = FileRecord {
        base: Base::None,
        store: None,
        refusal: Some(crate::record::Refusal {
            cause: Cause::NoPage(Reason("a bad line".into())),
            saw: Some(TextHash::of("a bad text")),
            names: Default::default(),
            page: None,
        }),
        ..synced("", None)
    };
    let world = World::new(gone(), &[(p1(), "one")]);
    let end = world.run(Job::WriteOut(p1()), Some(&refused));
    let opened = end.opened.expect("an open write").open_write;
    let change = opened.expect("an open write").change;
    assert!(matches!(change, FileChange::New { path, .. } if path == file()));
}

// All cases, not drawn ones: each kind of a write.
#[test]
fn a_record_whose_save_failed_is_given_back_without_an_open_write() {
    let base = page_text("one");
    let synced = synced(&base, None);
    for (world, record) in [
        (World::new(gone(), &[(p1(), "one")]), None),
        (World::new(text(&base), &[(p1(), "newer")]), Some(&synced)),
        (
            World {
                alone: true,
                ..without_page(text(&base), Store::Deleted)
            },
            Some(&synced),
        ),
    ] {
        let world = World {
            records_fail: true,
            ..world
        };
        let end = world.run(Job::WriteOut(p1()), record);
        assert!(end.failed.is_some(), "{end:?}");
        assert!(end.after.is_none(), "{end:?}");
        let opened = end.opened.expect("a record that can be on the disk");
        assert_eq!((&opened.file, &opened.page), (&file(), &p1()));
        assert_eq!(opened.open_write, None);
        assert_eq!(opened.base, record.map_or(Base::None, |r| r.base.clone()));
        let calls = world.calls.lock().expect("no panic").clone();
        assert!(!calls.contains(&"change"), "{calls:?}");
    }
}

// All cases, not drawn ones: how long the cut text stood, and whether a record
// names the file.
#[test]
fn a_cut_text_at_the_path_of_a_page_without_a_file_is_asked_about_when_it_stays() {
    for (age_ms, asked) in [(0, false), (4_999, false), (5_000, true), (60_000, true)] {
        let mut cut = shown("page block:p1\non");
        let world = World::new(gone(), &[(p1(), "one")]);
        let wall = world.job(Job::WriteOut(p1()), None).given.now.wall.0;
        cut.stamp.modified_ns = i128::from(wall - age_ms) * 1_000_000;
        let world = World::new(DiskSeen::CutInLetter(cut.clone()), &[(p1(), "one")]);
        let after = world.run(Job::WriteOut(p1()), None).after.expect("an end");
        let refusals: Vec<_> = (after.changes.iter())
            .map(|change| match change {
                RecordChange::Record(r) => (r.page.clone(), r.refusal.clone().expect("a refusal")),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(refusals.len(), usize::from(asked), "{age_ms}");
        for (page, refusal) in refusals {
            assert_eq!(page, p1());
            assert_eq!(refusal.cause, Cause::CutInLetter);
            assert_eq!(refusal.saw, Some(TextHash::of(&cut.text)));
            assert!(
                refusal.page.is_some(),
                "without it the user gets no question"
            );
        }
    }
}

// All cases, not drawn ones: whether Holon had deleted the page, whether the
// first try has no record yet, and whether the file changed in the stop.
#[test]
fn a_page_that_a_stopped_take_in_made_again_is_told_after_the_start() {
    let shown = page_text("one\nadded");
    let record = |mark| synced(&page_text("one"), mark);
    let world = without_page(text(&shown), Store::Deleted);
    let rows = plan_of(&world, Job::TakeIn(file()), &record(None))
        .marks
        .hidden;
    let row = rows.iter().find(|row| row.line == p1());
    let row = row
        .expect("the mark says that the page lives again")
        .clone();
    assert!(row.back && row.fields.is_empty(), "{row:?}");

    let end = world.run(Job::TakeIn(file()), Some(&record(None)));
    let changes = &end
        .after
        .as_ref()
        .unwrap_or_else(|| panic!("{end:?}"))
        .changes;
    let ends =
        |c: &RecordChange| matches!(c, RecordChange::EndHidden { line, .. } if *line == p1());
    assert!(changes.iter().any(ends), "{changes:?}");

    for deleted in [false, true] {
        for stopped in [false, true] {
            for later in ["one\nadded", "one\nadded\nlater"] {
                let mark = stopped.then(|| TakenText::Known(TextHash::of(&shown)));
                let record = record(mark);
                let world = World::new(text(&page_text(later)), &[(p1(), "one\nadded")]);
                let mut job = world.job(Job::TakeIn(file()), Some(&record));
                let known = deleted.then(|| (p1(), row.clone()));
                job.given.hidden = Arc::new(known.into_iter().collect());
                let plan = now(job.read()).expect("a plan").plan;
                let case = format!("deleted {deleted}, stopped {stopped}, {later:?}: {plan:?}");
                assert_eq!(plan.notes.contains(&life()), deleted && stopped, "{case}");
            }
        }
    }
}
