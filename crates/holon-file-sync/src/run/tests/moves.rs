//! The table of `moves/tests.rs`, taken in by whole jobs in place of the
//! decisions alone.

use super::*;
use crate::moves::tests as table;
use crate::moves::tests::Pages;
use crate::moves::tests::Text;
use crate::record::LineMark;
use crate::record::Row;
use crate::record::Wait;

/// The files, the store and the records of one job over the world of the table.
struct Around<'w> {
    world: Mutex<&'w mut table::World>,
    /// What Holon does after the decision.
    beside: Mutex<Option<Pages>>,
}

/// The last line of each file and page: a file that lost its last line is a
/// question to the user, and the table is not about that.
fn foot(f: usize) -> LineId {
    EntityUri::block(&format!("foot-{f}"))
}

fn page_text(f: usize, blocks: &[StoredBlock]) -> Arc<str> {
    let text = MarkedLines
        .render(&file(), blocks)
        .expect("no bad line")
        .text;
    let end = if text.ends_with('\n') { "" } else { "\n" };
    format!("{text}{end}foot {{foot-{f}}}").into()
}

fn page_blocks(f: usize, text: &str, page: &StoredBlock) -> Text {
    let parsed = MarkedLines.parse(&file(), text).expect("a page");
    assert!(
        parsed.without_id.is_empty() && parsed.seconds.is_empty(),
        "{text}"
    );
    let lines = parsed.blocks[1..].iter().map(timeless);
    std::iter::once(page.clone())
        .chain(lines.filter(|b| b.block.id != foot(f)))
        .collect()
}

fn timeless(b: &StoredBlock) -> StoredBlock {
    StoredBlock {
        block: Block {
            created_at: 0,
            updated_at: 0,
            ..Block::new_text(
                b.block.id.clone(),
                b.place.parent.clone(),
                b.block.content.clone(),
            )
        },
        place: b.place.clone(),
    }
}

fn at(modified_ns: i128) -> Stamp {
    Stamp {
        modified_ns,
        size: 1,
        inode: 1,
    }
}

impl table::World {
    fn number(&self, file: &FileKey) -> usize {
        let at = self.keys.iter().position(|k| k == file);
        at.unwrap_or_else(|| panic!("{file:?} is no file of the table"))
    }

    fn record_of(&self, f: usize) -> FileRecord {
        let d = &self.disks[f];
        FileRecord {
            file: self.keys[f].clone(),
            page: self.pages[f].clone(),
            store: Some(StoreVersion(d.rest.version.to_string())),
            being_taken_in: d.rest.taken,
            open_write: d.open.as_ref().map(|open| OpenWrite {
                change: FileChange::Exchange {
                    path: self.keys[f].clone(),
                    expect: Shown {
                        text: page_text(f, &d.base),
                        stamp: at(1),
                        young: false,
                    },
                    text: page_text(f, open),
                },
                lines: open.iter().map(|b| b.block.id.clone()).collect(),
                slot: SlotName("open".into()),
            }),
            lines: d.marks.clone(),
            new_ids: d.rest.new_ids.clone(),
            refusal: d.rest.refusal.clone(),
            waits: d.rest.waits.clone(),
            ..synced(&page_text(f, &d.base), None)
        }
    }

    fn save_record(&mut self, record: &FileRecord) {
        let f = self.number(&record.file);
        let page = self.disks[f].text[0].clone();
        let disk = &mut self.disks[f];
        if let Base::Known { text, .. } = &record.base {
            disk.base = page_blocks(f, text, &page);
        }
        disk.open = record.open_write.as_ref().map(|w| match &w.change {
            FileChange::Exchange { text, .. } => page_blocks(f, text, &page),
            other => unreachable!("no case makes {other:?}"),
        });
        disk.marks = record.lines.clone();
        disk.rest = table::RestOfRecord {
            new_ids: record.new_ids.clone(),
            taken: record.being_taken_in,
            refusal: record.refusal.clone(),
            waits: record.waits.clone(),
            version: (record.store.as_ref()).map_or(0, |v| v.0.parse().expect("a number")),
        };
    }

    fn slot_rows(&self) -> Vec<SlotRow> {
        let rows = self.slots.iter().enumerate().map(|(n, (text, copies))| {
            let f = self.pages.iter().position(|p| *p == text[0].block.id);
            let f = f.expect("a page of the table");
            let text = page_text(f, text);
            SlotRow {
                name: SlotName(format!("s{n}")),
                page: self.pages[f].clone(),
                file: self.keys[f].clone(),
                decided: (at(1), TextHash::of(&text)),
                old: Base::Known { text, stamp: None },
                new_ids: Vec::new(),
                holds: crate::record::Holds::Own,
                read: None,
                came_off: WallTime(n as i64),
                changed: None,
                back: BTreeSet::new(),
                pasted: BTreeSet::new(),
                copies: copies.clone(),
                store: None,
                was_page_for: Duration::ZERO,
            }
        });
        rows.collect()
    }

    /// As the net gives it for this file.
    fn given(&self, f: usize) -> Given {
        let slots = self.slot_rows();
        let mut holders: BTreeMap<LineId, BTreeSet<Row>> = BTreeMap::new();
        let mut names = |text: &[StoredBlock], row: Row| {
            for b in &text[1..] {
                (holders.entry(b.block.id.clone()).or_default()).insert(row.clone());
            }
        };
        for (g, d) in self.disks.iter().enumerate() {
            names(&d.text, Row::OnDisk(self.keys[g].clone()));
            for text in std::iter::once(&d.base).chain(&d.open) {
                names(text, Row::Record(self.keys[g].clone()));
            }
        }
        for ((text, _), row) in self.slots.iter().zip(&slots) {
            names(text, Row::Slot(row.name.clone()));
        }
        for (d, key) in self.disks.iter().zip(&self.keys) {
            for id in d.marks.keys() {
                (holders.entry(id.clone()).or_default()).insert(Row::Record(key.clone()));
            }
        }
        let record = self.record_of(f);
        Given {
            store_saved: Default::default(),
            read_before: None,
            read_record: None,
            read_is_over: false,
            read_is_cut: false,
            read_at_old_home: false,
            texts_answered: Vec::new(),
            marked: record.being_taken_in,
            record: Some(Arc::new(record)),
            slot: None,
            slots: (slots.iter())
                .filter(|s| s.page == self.pages[f])
                .cloned()
                .collect(),
            removed: Arc::default(),
            stood: Arc::default(),
            no_file: None,
            without_file: Arc::default(),
            unread_pages: Arc::default(),
            silent: Arc::default(),
            home: None,
            look_named: None,
            look_without_id: false,
            alone: false,
            where_is: None,
            homes: Default::default(),
            slots_of_pages: Default::default(),
            unwanted: Arc::default(),
            gone_together: None,
            unsure: Arc::default(),
            other_files: Arc::default(),
            home_was_there: false,
            new_file_lines: Arc::default(),
            line_files: Arc::default(),
            in_unread_slot: false,
            may_be_in: None,
            asked_path: None,
            first_look: false,
            came_back: false,
            came_after_it: false,
            stood_beside: false,
            joined: false,
            page_saved: None,
            holders: Arc::new(holders),
            unsaved: Arc::default(),
            records: Arc::new(
                (0..3)
                    .map(|g| (self.keys[g].clone(), Arc::new(self.record_of(g))))
                    .collect(),
            ),
            holder_slots: slots.into(),
            path_owner: None,
            leaves_with_its_top: false,
            waited: self.now - self.disks[f].marked,
            begun: Arc::default(),
            hidden: Arc::new(self.hidden.clone()),
            other_save: None,
            notes: Arc::default(),
            phase: Phase::Running,
            now: Now {
                awake: self.now,
                wall: WallTime(0),
            },
            was_page_for: Duration::ZERO,
            cut_before: None,
            tail_before: None,
            gave_up: Arc::default(),
            applying: Arc::default(),
            first_write: None,
            opened: Arc::default(),
        }
    }

    fn read_with_job(&mut self, f: usize, beside: Option<Pages>, stops: bool) {
        if self.disks[f].refused {
            return;
        }
        self.run_job(f, Job::TakeIn(self.keys[f].clone()), beside, stops);
    }

    fn text_now(&self, f: usize) -> String {
        let torn = if self.disks[f].refused { "\ntorn" } else { "" };
        format!("{}{torn}", page_text(f, &self.disks[f].text))
    }

    /// The job that the net starts for this file now: a take-in for a text that
    /// is news, for the mark of a write, or when a row changed that a line
    /// waits for; a write while it is owed, or when the file of a page changed.
    fn due(&self, f: usize, owed: bool) -> Option<Job> {
        let d = &self.disks[f];
        let base = |g: usize| self.record_of(g).synced().expect("a last sync");
        let changed = |wait: &Wait| {
            let now = match &wait.row {
                Row::OnDisk(file) => TextHash::of(&self.text_now(self.number(file))),
                Row::Record(file) => base(self.number(file)),
                Row::Page(page) => {
                    let g = self.pages.iter().position(|p| p == page);
                    base(g.expect("a page of the table"))
                }
                row => panic!("no job waits for {row:?}"),
            };
            wait.held != Some(now).into()
        };
        let (pages, files): (Vec<&Wait>, Vec<&Wait>) =
            (d.rest.waits.iter()).partition(|w| matches!(w.row, Row::Page(_)));
        if d.refused {
            None
        } else if page_text(f, &d.text) != page_text(f, &d.base)
            || d.rest.taken.is_some()
            || files.into_iter().any(changed)
        {
            Some(Job::TakeIn(self.keys[f].clone()))
        } else {
            (owed || pages.into_iter().any(changed)).then(|| Job::WriteOut(self.pages[f].clone()))
        }
    }

    fn run_job(&mut self, f: usize, job: Job, beside: Option<Pages>, stops: bool) {
        let given = self.given(f);
        self.run_given(f, job, given, beside, stops);
    }

    fn run_given(&mut self, f: usize, job: Job, given: Given, beside: Option<Pages>, stops: bool) {
        let around = Around {
            world: Mutex::new(self),
            beside: Mutex::new(beside),
        };
        let ports = Ports {
            files: &around,
            store: &around,
            records: &around,
            follow: &around,
            format: &MarkedLines,
            merge: &NoMerge,
        };
        let end = now(JobRun::new(job, given, ports).finish());
        if stops {
            return;
        }
        assert_eq!(end.failed, None, "{end:?}");
        let after = end.after.expect("each port answers");
        now(RecordPort::save(&around, &after.changes)).expect("the records are saved");
        self.disks[f].marked = self.now;
    }
}

#[async_trait]
impl FilePort for Around<'_> {
    async fn read(&self, file: &FileKey) -> DiskSeen {
        let world = self.world.lock().expect("no panic");
        DiskSeen::Text(Shown {
            text: world.text_now(world.number(file)).into(),
            stamp: at(2),
            young: false,
        })
    }

    async fn list(
        &self,
        _: &Scope,
        _: Option<crate::listing::Known>,
    ) -> Result<Listing, ListError> {
        unimplemented!()
    }

    async fn change(&self, change: &FileChange, _: &SlotName) -> FileEnd {
        let FileChange::Exchange { path, expect, text } = change else {
            unreachable!("no case makes {change:?}")
        };
        let mut world = self.world.lock().expect("no panic");
        let f = world.number(path);
        assert_eq!(*expect.text, *world.text_now(f));
        let page = world.disks[f].text[0].clone();
        let old = std::mem::replace(&mut world.disks[f].text, page_blocks(f, text, &page));
        world.disks[f].refused = false;
        let copies = crate::moves::waiting_copies(&world.disks[f].marks);
        world.slots.push((old, copies));
        FileEnd::Changed {
            came_off: Some(expect.clone()),
            now: Some(DiskSeen::Text(Shown {
                text: text.clone(),
                stamp: at(2),
                young: false,
            })),
        }
    }

    async fn free_slot(&self, _: &FileKey) -> Result<SlotName, Failure> {
        Ok(SlotName("open".into()))
    }

    async fn look_at_slot(&self, _: &SlotName) -> SlotSeen {
        SlotSeen::Stamp(at(1))
    }

    async fn read_slot(&self, _: &SlotName) -> DiskSeen {
        unimplemented!()
    }

    async fn remove_slot(
        &self,
        _: &SlotName,
        _: &(Stamp, TextHash),
        _: crate::file_port::WithoutAnswer,
    ) -> SlotEnd {
        unimplemented!()
    }

    /// A copy has the whole page; the table names the lines that must be in it.
    async fn keep(&self, copy: &KeptCopy, _: WallTime) -> Result<FileKey, Reason> {
        let mut world = self.world.lock().expect("no panic");
        let Ok(parsed) = MarkedLines.parse(&file(), &copy.text) else {
            // The whole text that was refused.
            return Ok(FileKey::parse("kept.org").expect("a path"));
        };
        let lines = parsed.blocks[1..].iter().map(table::kept);
        let wished: Vec<String> = lines.filter(|l| world.wished.contains(l)).collect();
        if wished.is_empty() {
            world.told.insert(format!("a copy of {:?}", copy.text));
        }
        world.told.extend(wished);
        Ok(FileKey::parse("kept.org").expect("a path"))
    }
}

#[async_trait]
impl StorePort for Around<'_> {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let world = self.world.lock().expect("no panic");
        let page_of = |p: &PageId| world.pages.iter().position(|q| q == p);
        let pages = wants.pages.iter().map(|page| {
            let Some(f) = page_of(page) else {
                return PageView::Absent;
            };
            let (mut blocks, below) = table::split(&world.store[f]);
            // The table is not about names: Holon has the title that the file
            // shows.
            let shown = MarkedLines.parse(&file(), &page_text(f, &blocks));
            blocks[0].block.content = shown.expect("a page").blocks[0].block.content.clone();
            let last = (world.store[f][1..].iter())
                .rev()
                .find(|b| b.place.parent == *page)
                .map(|b| b.block.id.clone());
            blocks.push(StoredBlock {
                block: Block {
                    created_at: 0,
                    updated_at: 0,
                    ..Block::new_text(foot(f), page.clone(), "foot")
                },
                place: Place {
                    parent: page.clone(),
                    after: last,
                },
            });
            PageView::Loaded {
                doc: StoreDoc::Global,
                mount: None,
                above: Vec::new(),
                blocks,
                below,
            }
        });
        let pages: Vec<PageView> = pages.collect();
        let lines = wants.lines.iter().map(|want| {
            let on_view = pages.iter().find_map(|page| match page {
                PageView::Loaded { blocks, .. } => blocks.iter().find(|b| b.block.id == want.line),
                _ => None,
            });
            let now = match (on_view, table::find(&world.store, &want.line)) {
                (Some(b), _) => LineNow::Here(Box::new(b.clone())),
                (None, Some((p, b))) => LineNow::Elsewhere {
                    page: world.pages[p].clone(),
                    block: Box::new(b.clone()),
                },
                (None, None) if want.in_base && world.deleted.contains(&want.line) => {
                    LineNow::Deleted
                }
                (None, None) => LineNow::NotHeld,
            };
            (want.line.clone(), now)
        });
        Ok(StoreView {
            lines: lines.collect(),
            pages,
            version: StoreVersion(world.changes.to_string()),
            holds: vec![(StoreDoc::Global, ChangeNo(world.changes))],
            has_shares: false,
            older_than_known: false,
        })
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        let mut world = self.world.lock().expect("no panic");
        if world.stops_before_change {
            return Err(EndNotKnown("Holon stopped".into()));
        }
        if let Some(pages) = self.beside.lock().expect("no panic").take() {
            world.holon(pages);
        }
        if !change.expects.iter().all(|(_, e)| world.holds(e)) {
            return Ok(Applied::Stale(Vec::new()));
        }
        let before = world.store.clone();
        for write in &change.writes {
            let write = match write {
                BlockWrite::Create { block, moved_from } => BlockWrite::Create {
                    block: Box::new(timeless(block)),
                    moved_from: moved_from.clone(),
                },
                other => other.clone(),
            };
            table::apply(&mut world.store, &write);
        }
        let ids = before.iter().flatten().map(|b| b.block.id.clone());
        world.deleted.extend(ids);
        let store = world.store.clone();
        (world.deleted).retain(|id| table::find(&store, id).is_none());
        (world.deleted_by_holon).retain(|id| table::find(&store, id).is_none());
        world.changes += 1;
        Ok(Applied::Done(ChangeNo(world.changes)))
    }

    async fn apply_decided(
        &self,
        _: &Wants,
        _: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        unimplemented!()
    }

    async fn save(&self, _: &StoreDoc) -> Result<ChangeNo, Reason> {
        Ok(ChangeNo(self.world.lock().expect("no panic").changes))
    }

    async fn old_lines(&self, _: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        unimplemented!()
    }
}

#[async_trait]
impl RecordPort for Around<'_> {
    async fn load(&self) -> Result<Loaded, RecordError> {
        unimplemented!()
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
        let mut world = self.world.lock().expect("no panic");
        for change in changes {
            match change {
                RecordChange::Mark { file, text, .. } => {
                    let f = world.number(file);
                    world.disks[f].rest.taken = Some(*text);
                }
                RecordChange::Record(record) => world.save_record(record),
                RecordChange::OtherMarks(other) => {
                    let f = world.number(&other.file);
                    let mut record = world.record_of(f);
                    record.learn(other);
                    world.disks[f].marks = record.lines;
                }
                RecordChange::Notes(notes) => {
                    let told = notes.iter().map(table::told);
                    world.told.extend(told);
                }
                // The table has the slot since the change of the file.
                RecordChange::Slot(_) | RecordChange::EndSlot(_) => {}
                // `keep` told it.
                RecordChange::Kept(_) => {}
                RecordChange::Hidden(row) if row.fields.is_empty() => {
                    world.hidden.insert(row.line.clone(), row.clone());
                }
                RecordChange::EndHidden { line, .. } => _ = world.hidden.remove(line),
                other => unreachable!("no case makes {other:?}"),
            }
        }
        Ok(())
    }
}

#[async_trait]
impl FollowPort for Around<'_> {
    async fn follow(&self, _: &FileKey, _: &str, _: Owed) -> Result<(), Reason> {
        unimplemented!()
    }
}

// The fixed cases of the table, not drawn ones: the drawn ones run in
// `moves/property.rs`.
#[test]
fn a_line_in_two_files_ends_as_the_user_expects_after_whole_jobs() {
    const HOLON_MOVED_IT_ON: &str =
        "an edited paste is read, Holon moves its line, and the cut is read after that";
    const MOVED_BESIDE_ITS_PASTE: &str =
        "Holon moves an original with an edit in its file to an untouched paste";
    const EDITED_WHERE_IT_WAS: &str = "a line that Holon moved and the user edits in the old file";
    const MOVED_BACK_AND_EDITED: &str =
        "a line that Holon moved back, after a stop and an edit in it";
    // The id of a copy comes from its file, its line and its parent alone.
    let copy_id = blake3::hash(b"B.md\0block:x\0block:B\0\x000").to_hex();
    let kept_beside_its_paste = format!(
        r#"a copy of "page block:B\nz {{z}}\none {{copy-{}}}\none {{x}}\n>c {{c}}\nfoot {{foot-1}}""#,
        &copy_id[..32]
    );
    // Holon deleted the line before a file brought it: a job knows it from the
    // record or the saved row of the other file.
    let more = [
        (
            "Holon deletes the line above one that is cut",
            "note life d",
        ),
        (
            "Holon deletes the line above one that waits for its paste",
            "note life d",
        ),
        (
            "a paste of a line that Holon deleted, read when no file has the line",
            "note life x",
        ),
        // OLDORNEW1987: the job cannot know if the person saw the word.
        (
            HOLON_MOVED_IT_ON,
            r#"a copy of "page block:B\nz {z}\none {x}\nfoot {foot-1}""#,
        ),
        (MOVED_BESIDE_ITS_PASTE, &kept_beside_its_paste),
        (
            EDITED_WHERE_IT_WAS,
            r#"a copy of "page block:B\nz {z}\none {x}\nfoot {foot-1}""#,
        ),
        (
            MOVED_BACK_AND_EDITED,
            r#"a copy of "page block:A\nx {x}\ny {y}\nfoot {foot-0}""#,
        ),
    ];
    // A job reads the records, so it knows that a stop took the change away,
    // and the deleted line stays away.
    let ends = [(
        "after a stop: a cut line comes back, a child",
        ["", "z x", ""],
    )];
    let wrong = table::wrong_ends(table::World::read_with_job, &more, &ends);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Assures that a job of the old file keeps what Holon did to a cut line whose
/// paste nobody has read. Each input there is stands here, so none is drawn:
/// the first job of the old file (none: the paste is read while the line
/// waits), whether Holon deleted the line, and whether the paste comes.
#[test]
fn a_cut_line_that_holon_deleted_before_its_late_paste_has_one_note() {
    let (a, b) = (0, 1);
    let mut wrong = Vec::new();
    for first in [None, Some(false), Some(true)] {
        for deleted in [false, true] {
            for pasted in [false, true] {
                let case = format!("write first {first:?}, deleted {deleted}, pasted {pasted}");
                let mut world = table::World::new(["x .c ..d", "z", ""]);
                world.save(a, "x .c", false);
                world.save(b, "z d", false);
                world.read_with_job(a, None, false);
                let waits = world.disks[a].marks.get(&table::id("d"));
                assert!(
                    matches!(waits, Some(LineMark::Waits { was: Some(_), .. })),
                    "{case}: {waits:?}"
                );
                world.save(b, "z", false);
                if deleted {
                    world.holon(["x", "z", ""]);
                }
                if let Some(writes) = first {
                    let job = if writes {
                        Job::WriteOut(world.pages[a].clone())
                    } else {
                        Job::TakeIn(world.keys[a].clone())
                    };
                    world.run_job(a, job, None, false);
                }
                if pasted {
                    world.save(b, "z d", false);
                    world.read_with_job(b, None, false);
                }
                let mut seen = Vec::new();
                for _ in 0..2 {
                    rest(
                        &mut world,
                        [a, b, 2],
                        &mut [None, None, None],
                        &mut BTreeSet::new(),
                        &case,
                    );
                    seen.push(world.seen());
                    world.told.clear();
                }
                let pages = [
                    if deleted { "x" } else { "x .c" },
                    if pasted { "z d" } else { "z" },
                    "",
                ];
                let note = (deleted && pasted).then(|| "note life d".to_string());
                let end = |notes| (pages.map(str::to_string), notes);
                let wanted = [end(BTreeSet::from_iter(note)), end(BTreeSet::new())];
                if seen != wanted {
                    wrong.push(format!("{case}: {seen:?}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The net until nothing is due. `written`: the pages that need no write.
/// `asked`: the texts of which a write asked for a take-in, each one once.
fn rest(
    world: &mut table::World,
    order: [usize; 3],
    written: &mut [Option<Text>; 3],
    asked: &mut BTreeSet<(usize, String)>,
    name: &str,
) {
    for _ in 0..12 {
        let mut started = false;
        for f in order {
            let owed = written[f].as_ref() != Some(&world.store[f]);
            let Some(job) = world.due(f, owed) else {
                continue;
            };
            started = true;
            let writes = matches!(job, Job::WriteOut(_));
            world.run_job(f, job, None, false);
            if writes && world.disks[f].rest.taken.is_none() {
                written[f] = Some(world.store[f].clone());
            } else if !writes {
                // The net compares the page after each take-in.
                written[f] = None;
            } else {
                assert!(asked.insert((f, world.text_now(f))), "{name}: asks again");
            }
        }
        if !started {
            return;
        }
    }
    panic!("{name}: no rest");
}

/// Holon moved x from A to B and wrote B. The user cuts x from B while the
/// write of A is owed. Not drawn: the cases are few and each runs in all orders
/// of the three files.
#[test]
fn a_line_cut_from_its_new_file_goes_back_to_the_old_one_that_shows_it() {
    struct Case {
        name: &'static str,
        start: Pages,
        moved: Pages,
        /// What C shows, which cannot be read, and the text that follows.
        third: Option<(&'static str, &'static str)>,
        /// Holon moved x to C first, and wrote C.
        over: Option<Pages>,
        /// A cannot be read any more, and the user lets Holon write it again.
        rewritten: bool,
        end: Pages,
        /// The end when C takes the line back before A.
        or: Option<Pages>,
        also: &'static [&'static str],
    }
    let plain = Case {
        name: "a line",
        start: ["x=one y", "z", ""],
        moved: ["y", "z x=one", ""],
        third: None,
        over: None,
        rewritten: false,
        end: ["x=one y", "z", ""],
        or: None,
        also: &["note put back x"],
    };
    let cases = [
        Case {
            name: "the old file is refused and written again",
            rewritten: true,
            ..plain
        },
        Case {
            name: "a line that Holon edited",
            moved: ["y", "z x=new", ""],
            end: ["x=new y", "z", ""],
            ..plain
        },
        Case {
            name: "a line with its child",
            start: ["x=one .c y", "z", ""],
            moved: ["y", "z x=one .c", ""],
            end: ["x=one .c y", "z", ""],
            ..plain
        },
        Case {
            name: "a line that Holon moved over a third page",
            over: Some(["y", "z", "x=one"]),
            or: Some(["y", "z", "x=one"]),
            ..plain
        },
        Case {
            name: "a third file named it",
            third: Some(("x=one", "")),
            ..plain
        },
        Case {
            name: "a third file has it",
            third: Some(("x=one", "x=one")),
            end: ["y", "z", "x=one"],
            also: &[],
            ..plain
        },
        plain,
    ];
    for case in cases {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let name = format!("{} {order:?}", case.name);
            let mut world = table::World::new(case.start);
            if let Some(pages) = case.over {
                world.holon(pages);
                world.run_job(2, Job::WriteOut(world.pages[2].clone()), None, false);
            }
            world.holon(case.moved);
            world.run_job(1, Job::WriteOut(world.pages[1].clone()), None, false);
            world.save(1, "z", false);
            if let Some((unread, _)) = case.third {
                world.save(2, unread, true);
            }
            if case.rewritten {
                world.save(0, "x=one y", true);
                world.run_job(0, Job::TakeIn(world.keys[0].clone()), None, false);
            }
            let mut written: [Option<Text>; 3] = [None, Some(world.store[1].clone()), None];
            let mut asked = BTreeSet::new();
            rest(&mut world, order, &mut written, &mut asked, &name);
            if let Some((_, now)) = case.third {
                world.save(2, now, false);
                rest(&mut world, order, &mut written, &mut asked, &name);
            }
            if case.rewritten {
                let refusal = world.disks[0].rest.refusal.clone().expect("a refused text");
                let answer = Answer {
                    choice: Choice::RewriteFromStore,
                    saw: Versions {
                        file: refusal.saw,
                        page: refusal.page,
                    },
                    by: By::User,
                };
                let job = Job::Answer(Asked::File(world.keys[0].clone()), answer);
                world.run_job(0, job, None, false);
                assert!(!world.disks[0].refused, "{name}: not written");
                if world.disks[0].rest.taken.is_some() {
                    assert!(asked.insert((0, world.text_now(0))), "{name}: asks again");
                } else {
                    written[0] = Some(world.store[0].clone());
                }
                rest(&mut world, order, &mut written, &mut asked, &name);
            }
            let also = case.also.iter().map(|s| s.to_string()).collect();
            let (ends, notes) = world.seen();
            let right = [Some(case.end), case.or].into_iter().flatten();
            assert!(
                right.map(|e| e.map(str::to_string)).any(|e| e == ends),
                "{name}: {ends:?}"
            );
            assert_eq!(notes, also, "{name}");
            for (f, disk) in world.disks.iter().enumerate() {
                let page = page_text(f, &table::split(&world.store[f]).0);
                assert_eq!(page_text(f, &disk.text), page, "{name}");
            }
        }
    }
}

/// Holon typed into a line of A and wrote A. The user cuts x from A and pastes
/// it into B, whose take-in hears of A at its start, or only when the store
/// names A: the end is the same. A text without the word of Holon does not take
/// it away: the word stands, with a note and a copy of the text. An edit of a
/// line that Holon left as it was goes in. Not drawn: the job has no other
/// input here.
#[test]
fn a_word_of_holon_stands_over_a_paste_also_when_the_job_hears_late_of_its_page() {
    for late in [false, true] {
        for (typed, rest, pasted, end, is_told) in [
            ("x=new y", "y", "x=one", "x=new", true),
            ("x=new y", "y", "x=new", "x=new", false),
            ("x=new y", "y", "x=other", "x=new", true),
            ("x=one y=new", "y=new", "x=other", "x=other", false),
        ] {
            let name = format!("{typed}, {pasted}, late: {late}");
            let mut world = table::World::new(["x=one y", "z", ""]);
            world.holon([typed, "z", ""]);
            world.run_job(0, Job::WriteOut(world.pages[0].clone()), None, false);
            world.save(0, rest, false);
            world.save(1, &format!("z {pasted}"), false);
            let mut given = world.given(1);
            if late {
                given.holders = Arc::default();
                let records = std::mem::take(&mut given.records);
                let homes = records.values().map(|r| (r.page.clone(), r.clone()));
                given.homes = Arc::new(Mutex::new(homes.collect()));
                let slots = std::mem::take(&mut given.holder_slots);
                assert_eq!(slots.len(), 1, "{name}");
                let slots = slots.iter().map(|row| {
                    let of_page = BTreeMap::from([(row.name.clone(), row.clone())]);
                    (row.page.clone(), of_page)
                });
                given.slots_of_pages = Arc::new(Mutex::new(slots.collect()));
            }
            let job = Job::TakeIn(world.keys[1].clone());
            world.run_given(1, job, given, None, false);
            let (ends, notes) = world.seen();
            assert_eq!(ends, [rest, &format!("z {end}"), ""], "{name}");
            let is_older = is_told && pasted == "x=one";
            assert_eq!(
                notes.contains("note old text x"),
                is_older,
                "{name}: {notes:?}"
            );
            let told = |n: &String| n.starts_with("note") || n.starts_with("a copy");
            assert_eq!(notes.iter().any(told), is_told, "{name}: {notes:?}");
        }
    }
}

/// The user moves x from A to B, and back before Holon writes A: then A has the
/// text of its last sync again. Not drawn: only the order of the files is open.
#[test]
fn a_line_that_the_user_moves_back_stands_there_without_a_note() {
    let start = ["x=one y", "z", ""];
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        let name = format!("{order:?}");
        let mut world = table::World::new(start);
        world.save(0, "y", false);
        world.save(1, "z x=one", false);
        world.run_job(1, Job::TakeIn(world.keys[1].clone()), None, false);
        world.save(1, "z", false);
        world.save(0, start[0], false);
        let mut written = [None, Some(world.store[1].clone()), None];
        rest(&mut world, order, &mut written, &mut BTreeSet::new(), &name);
        let (ends, notes) = world.seen();
        assert_eq!(ends, start, "{name}");
        assert_eq!(notes, BTreeSet::new(), "{name}");
        for (f, disk) in world.disks.iter().enumerate() {
            let page = page_text(f, &table::split(&world.store[f]).0);
            assert_eq!(page_text(f, &disk.text), page, "{name}");
        }
    }
}

/// Holon moved x from B to A. The user cuts x and y from B, and then x from A,
/// whose take-in starts before the new record of B is saved. Holon stops, and
/// the user takes the cut of y back. Not drawn: the save of B lands before the
/// take-in of A tells B of x, or not, and both run.
#[test]
fn the_marks_for_another_file_leave_its_saved_record_as_it_is() {
    for landed in [false, true] {
        let mut world = table::World::new(["a", "x=one y=two z", ""]);
        let [take_a, take_b] = [0, 1].map(|f| Job::TakeIn(world.keys[f].clone()));
        let [write_a, write_b] = [0, 1].map(|f| Job::WriteOut(world.pages[f].clone()));
        world.holon(["a x=one", "y=two z", ""]);
        world.run_job(0, write_a, None, false);
        let old = world.record_of(1);
        world.save(1, "z", false);
        let cut = TextHash::of(&world.text_now(1));
        world.run_job(1, take_b.clone(), None, false);
        assert!(table::find(&world.store, &LineId::block("y")).is_none());
        let newer = world.record_of(1);

        world.save_record(&old);
        world.save(0, "a", false);
        let given = world.given(0);
        let on_disk = if landed {
            newer
        } else {
            FileRecord {
                being_taken_in: Some(TakenText::Known(cut)),
                ..old
            }
        };
        world.save_record(&on_disk);
        world.stops_before_change = true;
        world.run_given(0, take_a, given, None, true);
        world.stops_before_change = false;
        let told = world.record_of(1);
        assert_eq!(told.lines.get(&LineId::block("x")), Some(&LineMark::Copy));

        world.save(1, "y=two z=new", false);
        world.run_job(1, take_b, None, false);
        world.run_job(1, write_b, None, false);
        let (_, also) = world.seen();
        let text = world.text_now(1);
        assert!(
            text.contains("two") || also.iter().any(|a| a.contains(" y")),
            "landed {landed}: y went without a word: {text:?}, {also:?}"
        );
        let same = FileRecord {
            lines: on_disk.lines.clone(),
            ..told
        };
        assert_eq!(same, on_disk, "landed {landed}");
    }
}

/// The user moved x from A to B, and Holon moved it back to A. The user cuts it
/// from both files; the take-in of A deletes it. Holon's user undoes both, and
/// then B is read. Not drawn: the save of the last sync of B that has x landed
/// before the take-in of A, or lands after it, and both run.
#[test]
fn a_line_that_holon_brings_back_is_not_cut_by_a_record_that_was_not_saved() {
    let mut wrong = Vec::new();
    let x = LineId::block("x");
    for saved in [true, false] {
        let mut world = table::World::new(["x=one a", "b", ""]);
        let [take_a, take_b] = [0, 1].map(|f| Job::TakeIn(world.keys[f].clone()));
        let write_a = Job::WriteOut(world.pages[0].clone());
        let before = world.record_of(1);
        world.save(0, "a", false);
        world.save(1, "b x=one", false);
        world.run_job(1, take_b.clone(), None, false);
        world.run_job(0, take_a.clone(), None, false);
        let mut newer = world.record_of(1);
        world.holon(["a x=one", "b", ""]);
        world.run_job(0, write_a, None, false);
        world.save(1, "b", false);
        world.save(0, "a", false);
        world.save_record(if saved { &newer } else { &before });
        let mut given = world.given(0);
        if !saved {
            let holders = Arc::make_mut(&mut given.holders);
            let rows = holders.entry(x.clone()).or_default();
            rows.insert(Row::Record(newer.file.clone()));
            given.unsaved = Arc::new(BTreeMap::from([(newer.file.clone(), newer.page.clone())]));
        }
        world.run_given(0, take_a, given, None, false);
        assert!(table::find(&world.store, &x).is_none(), "saved {saved}");
        if !saved {
            // The net puts the marks into the record that waits.
            newer.learn_marks(&world.record_of(1).lines);
            world.save_record(&newer);
        }
        world.holon(["a", "b x=one", ""]);
        world.run_job(1, take_b, None, false);
        if table::find(&world.store, &x).is_none() {
            wrong.push(format!("saved {saved}: x went, {:?}", world.seen()));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
