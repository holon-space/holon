//! The name of a file and the title of its page follow each other.
//!
//! The list of cases is closed and short, so each test runs all of them in
//! place of drawn ones.

use super::*;

const BASE: &str = "page block:p1\none {l}\ntwo {m}";
const EDITED: &str = "page block:p1\none {l}\nother {m}";
const OTHER_PAGE: &str = "page block:p2\nq {q}";

/// As [`MarkedLines`], and the title of a page is the name of its file. The
/// place of a line without an id has that name too.
pub(super) struct NamedLines;

fn name_of(file: &FileKey) -> &str {
    let name = file.as_str().rsplit('/').next().expect("a name");
    name.strip_suffix(".org").expect("an org file")
}

impl Format for NamedLines {
    fn version(&self) -> FormatVersion {
        MarkedLines.version()
    }

    fn writes(&self, file: &FileKey) -> bool {
        MarkedLines.writes(file)
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        let mut parsed = MarkedLines.parse(file, text)?;
        parsed.blocks[0].block.content = name_of(file).to_string();
        let without_id = std::mem::take(&mut parsed.without_id);
        let at = |id: &EntityUri| match without_id.contains(id) {
            true => EntityUri::block(&format!("{}-{}", id.id(), name_of(file))),
            false => id.clone(),
        };
        for b in &mut parsed.blocks {
            b.block.id = at(&b.block.id);
            b.place.after = b.place.after.as_ref().map(at);
        }
        parsed.without_id = without_id.iter().map(at).collect();
        Ok(parsed)
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        MarkedLines.render(file, blocks)
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        MarkedLines.ids_in(text)
    }

    fn follows(&self, file: &FileKey, text: &str) -> Follows {
        MarkedLines.follows(file, text)
    }

    fn is_layout(&self, property: &str) -> bool {
        MarkedLines.is_layout(property)
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        let first = |title: &&str| title.split(' ').next().expect("a word").to_string();
        let first: Vec<_> = titles.iter().map(first).collect();
        MarkedLines.page_file(&first.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn collision_key(&self, file: &FileKey) -> String {
        file.as_str().to_lowercase()
    }

    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        (*page == ships()).then(|| "page block:ships\none {l}\ntwo {m}".into())
    }
}

/// A page that Holon ships with the lines `one` and `two`.
fn ships() -> PageId {
    EntityUri::block("ships")
}

fn key(path: &str) -> FileKey {
    FileKey::parse(path).expect("a path")
}

fn record_at(path: &str) -> FileRecord {
    FileRecord {
        file: key(path),
        ..synced(BASE, None)
    }
}

fn titles_written(world: &World) -> Vec<String> {
    let applied = world.applied.lock().expect("no panic");
    (applied.iter().flat_map(|change| &change.writes))
        .filter_map(|write| match write {
            BlockWrite::SetField {
                block,
                field: BlockWriteField::Content,
                value: Some(holon_api::Value::String(title)),
            } if *block == p1() => Some(title.clone()),
            _ => None,
        })
        .collect()
}

/// The store has the title `a`, and so has the old path.
#[test]
fn a_renamed_file_gives_its_name_to_the_page_and_nothing_else() {
    for (new, on_disk, title) in [
        ("c.org", BASE, Some("c")),
        ("c.org", EDITED, Some("c")),
        ("f/c.org", BASE, Some("c")),
        ("f/a.org", BASE, None),
        // Only the spelling differs: the one of the store stays.
        ("A.org", BASE, None),
    ] {
        let world = World {
            format: &NamedLines,
            lands: Some(0),
            other_files: Mutex::new([(key("a.org"), gone()), (key("f.org"), gone())].into()),
            home: Some(Home {
                file: key("a.org"),
                record: Some(Arc::new(record_at("a.org"))),
            }),
            ..World::new(text(on_disk), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(key(new)), None);
        assert_eq!(
            titles_written(&world),
            Vec::from_iter(title),
            "{new}: {end:?}"
        );
        let writes: usize = (world.applied.lock().expect("no panic").iter())
            .map(|change| change.writes.len())
            .sum();
        let edits = usize::from(on_disk == EDITED);
        // The page of the folder is made, and the page goes below it.
        let folder = 2 * usize::from(new.starts_with("f/"));
        assert_eq!(
            writes,
            edits + folder + usize::from(title.is_some()),
            "{new}"
        );
        let changes = &end.after.as_ref().expect("no failure").changes;
        assert!(
            changes.iter().any(|c| matches!(
                c,
                RecordChange::Record(r) if r.file == key(new) && r.refusal.is_none()
            )),
            "{new}: {changes:?}"
        );
    }
}

/// The store has the title `a`, and the file `A` got the name `c`: no file
/// shows the title then. The mark holds it before the store changes, and a
/// refused change tells nothing.
#[test]
fn a_mark_holds_the_title_that_its_take_in_takes() {
    for lands in [Some(0), None] {
        let home = Home {
            file: key("A.org"),
            record: Some(Arc::new(record_at("A.org"))),
        };
        let world = World {
            format: &NamedLines,
            lands,
            other_files: Mutex::new([(key("A.org"), gone())].into()),
            home: Some(home),
            ..World::new(text(BASE), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(key("c.org")), None);
        let mark = |file| RecordChange::Mark {
            file: key(file),
            text: TakenText::Known(TextHash::of(BASE)),
            old_title: Some("a".into()),
        };
        let saved = world.saved.lock().expect("no panic");
        assert_eq!(saved[..], [mark("c.org"), mark("A.org")], "{lands:?}");
        let calls = world.calls.lock().expect("no panic");
        assert_eq!(calls[..2], ["record", "apply"], "{lands:?}");
        let told = old_titles(&end);
        assert_eq!(told, Vec::from_iter(lands.map(|_| "a")), "{end:?}");
    }
}

/// A stop came after the mark. The store has the title `a` now, as the new
/// name of the file `b`.
#[test]
fn a_start_tells_the_title_that_a_take_in_took_before_the_stop() {
    let known = TakenText::Known(TextHash::of(BASE));
    for (mark, before, told) in [
        (Some(known), Some("b more"), Some("b more")),
        (Some(TakenText::NotKnown), Some("b more"), Some("b more")),
        // The change never landed.
        (Some(known), Some("a"), None),
        (Some(known), None, None),
    ] {
        let record = FileRecord {
            file: key("b.org"),
            old_title: before.map(String::from),
            ..synced(BASE, mark)
        };
        let world = World {
            format: &NamedLines,
            other_files: Mutex::new([(key("b.org"), gone())].into()),
            home: Some(Home {
                file: key("b.org"),
                record: Some(Arc::new(record)),
            }),
            ..World::new(text(BASE), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(key("a.org")), None);
        assert_eq!(old_titles(&end), Vec::from_iter(told), "{end:?}");
        let changes = &end.after.as_ref().expect("no failure").changes;
        let ends = |c: &RecordChange| {
            matches!(c, RecordChange::Record(r)
                if r.file == key("a.org") && r.old_title.is_none() && r.being_taken_in.is_none())
        };
        assert!(changes.iter().any(ends), "{changes:?}");
    }
}

/// The store has the title `a`, the last sync had `b`, and the file is `c` now.
/// Only a title that no take-in brought is one of Holon.
#[test]
fn a_title_of_a_take_in_without_an_end_gives_way_to_the_next_name_of_the_file() {
    for (brought, title) in [
        (Some("a.org"), Some("c")),
        (Some("x.org"), None),
        (None, None),
    ] {
        let page = |file| {
            let mut page = NamedLines.parse(&key(file), BASE).expect("a page").blocks[0].clone();
            page.block.set_page(true);
            page
        };
        let begun = Begun {
            written: brought.map(page).into_iter().collect(),
            ..Begun::default()
        };
        let world = World {
            format: &NamedLines,
            lands: Some(0),
            other_files: Mutex::new([(key("b.org"), gone())].into()),
            home: Some(Home {
                file: key("b.org"),
                record: Some(Arc::new(record_at("b.org"))),
            }),
            ..World::new(text(BASE), &[(p1(), "one\ntwo")])
        };
        let mut unsure = world.unsure.lock().expect("no panic");
        unsure.beside.push(Arc::new(Mutex::new(begun)));
        drop(unsure);
        let end = world.run(Job::TakeIn(key("c.org")), None);
        assert_eq!(
            titles_written(&world),
            Vec::from_iter(title),
            "{brought:?}: {end:?}"
        );
        let copies = world.copies.lock().expect("no panic").len();
        assert_eq!(copies, usize::from(title.is_none()), "{brought:?}: {end:?}");
    }
}

/// The store has the title `a`, and no record knows the file: its name wins,
/// and one note tells the title that goes.
// Example, not a PBT: the drawn runs that lose records have the other inputs;
// here only the store change and the note count.
#[test]
fn a_file_without_a_record_keeps_its_name_and_tells_the_title() {
    for (file, title) in [("c.org", Some("c")), ("a.org", None), ("A.org", None)] {
        let world = World {
            format: &NamedLines,
            lands: Some(0),
            // A disk that takes A.org for a.org answers Gone for the name that
            // it does not show.
            other_files: Mutex::new(title.map(|_| (key("a.org"), gone())).into_iter().collect()),
            ..World::new(text(BASE), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(key(file)), None);
        assert_eq!(titles_written(&world), Vec::from_iter(title), "{end:?}");
        assert_eq!(old_titles(&end), Vec::from_iter(title.map(|_| "a")));
        let changes = &end.after.as_ref().expect("no failure").changes;
        let copy = |c: &RecordChange| matches!(c, RecordChange::Kept(_));
        assert!(!changes.iter().any(copy), "{changes:?}");
    }
}

pub(super) fn old_titles(end: &JobEnd) -> Vec<&str> {
    let changes = &end.after.as_ref().expect("no failure").changes;
    let notes = changes.iter().filter_map(|c| match c {
        RecordChange::Notes(notes) => Some(notes),
        _ => None,
    });
    notes
        .flatten()
        .filter_map(|note| match note {
            LineNote::OldTitle { title, .. } => Some(title.as_str()),
            _ => None,
        })
        .collect()
}

/// The store has the title `a`; the file has another name or another spelling.
#[test]
fn a_page_with_a_new_title_gives_it_to_its_file() {
    for (old, new, target) in [
        ("old.org", "a.org", gone()),
        ("f/old.org", "f/a.org", gone()),
        // A person keeps the file in this folder.
        ("f/a.org", "f/a.org", gone()),
        ("A.org", "A.org", gone()),
        ("old.org", "old.org", text(OTHER_PAGE)),
    ] {
        let taken = shown_text(&target).is_some();
        let world = World {
            format: &NamedLines,
            other_files: Mutex::new(
                [(key("a.org"), target.clone()), (key("f/a.org"), target)]
                    .into_iter()
                    .filter(|(path, _)| *path != key(old))
                    .collect(),
            ),
            ..World::new(text(BASE), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::WriteOut(p1()), Some(&record_at(old)));
        let changes = &end.after.as_ref().expect("no failure").changes;
        let homes: Vec<_> = (changes.iter())
            .filter_map(|c| match c {
                RecordChange::Record(r) => Some((
                    r.file.clone(),
                    matches!(&r.refusal, Some(r) if matches!(r.cause, Cause::PathTaken { .. })),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(homes, [(key(new), taken)], "{old}: {changes:?}");
        let ends = (changes.iter())
            .any(|c| matches!(c, RecordChange::End { file, .. } if *file == key(old)));
        assert_eq!(ends, old != new, "{old}: {changes:?}");
        assert!(end.kept.is_empty(), "{old}: {end:?}");
    }
}

/// Each device names its own file of a shared page.
#[test]
fn a_shared_page_and_its_file_keep_their_own_names() {
    let shared = || StoreDoc::Share("s".into());
    let world = World {
        format: &NamedLines,
        doc: shared(),
        lands: Some(0),
        other_files: Mutex::new([(key("a.org"), gone())].into()),
        home: Some(Home {
            file: key("a.org"),
            record: Some(Arc::new(record_at("a.org"))),
        }),
        ..World::new(text(BASE), &[(p1(), "one\ntwo")])
    };
    let end = world.run(Job::TakeIn(key("c.org")), None);
    assert_eq!(titles_written(&world), Vec::<String>::new(), "{end:?}");
    let world = World {
        format: &NamedLines,
        doc: shared(),
        other_files: Mutex::new([(key("a.org"), gone())].into()),
        ..World::new(text(BASE), &[(p1(), "one\ntwo")])
    };
    let end = world.run(Job::WriteOut(p1()), Some(&record_at("old.org")));
    let changes = &end.after.as_ref().expect("no failure").changes;
    let ended = (changes.iter()).any(|c| matches!(c, RecordChange::End { .. }));
    assert!(!ended && end.asks_path.is_none(), "{changes:?}");
}

/// A path that only a record has, and a disk that refuses the name. The changed
/// text goes into the file with the old name, and the record says why.
#[test]
fn a_file_that_gets_no_new_name_gets_its_text() {
    let refuses = Reason("no right".into());
    for (owner, no_move, cause) in [
        (Some(p2()), None, Cause::PathTaken { by: p2() }),
        (
            None,
            Some(Failure::Never(refuses.clone())),
            Cause::DiskRefuses(refuses),
        ),
    ] {
        let world = World {
            format: &NamedLines,
            other_files: Mutex::new([(key("a.org"), gone())].into()),
            path_owner: owner,
            no_move,
            ..World::new(text(BASE), &[(p1(), "one\nother")])
        };
        let end = world.run(Job::WriteOut(p1()), Some(&record_at("old.org")));
        let after = end.after.as_ref().expect("no failure");
        let refused = |c: &RecordChange| {
            matches!(c, RecordChange::Record(r) if r.file == key("old.org")
                && r.refusal.as_ref().is_some_and(|r| r.cause == cause))
        };
        assert!(after.changes.iter().any(refused), "{cause:?}: {end:?}");
        let disk = shown_text(&world.disk.lock().expect("no panic")).expect("the file stays");
        assert_eq!(&*disk.text, EDITED, "{cause:?}");
    }
}

fn answer_for(page: Option<TextHash>) -> Job {
    let saw = Versions { file: None, page };
    let choice = Choice::RewriteFromStore;
    Job::Answer(
        Asked::Page(p1()),
        Answer {
            choice,
            saw,
            by: By::User,
        },
    )
}

/// The file at the path of a new page went, and its record still stands.
#[test]
fn a_page_without_a_file_takes_a_path_only_when_no_record_has_it() {
    let page = "one\ntwo";
    let row = NoFile {
        page: p1(),
        why: WhyNoFile::GoneWithNews,
        base: Base::None,
        base_file: file(),
        lines: Default::default(),
        store: None,
        state: None,
    };
    // The first answer is about another state, and the job names the one of
    // now.
    let asked = {
        let world = World {
            format: &NamedLines,
            no_file: Some(row.clone()),
            ..World::new(gone(), &[(p1(), page)])
        };
        let end = world.run(answer_for(None), None);
        let changes = end.after.expect("no failure").changes;
        let [RecordChange::NoFile(asked)] = &changes[..] else {
            panic!("{changes:?}")
        };
        asked.clone()
    };
    for (owner, answers) in [Some(p2()), Some(p1()), None]
        .into_iter()
        .flat_map(|owner| [(owner.clone(), false), (owner, true)])
    {
        let waits = owner == Some(p2());
        let world = World {
            format: &NamedLines,
            path_owner: owner.clone(),
            no_file: answers.then(|| asked.clone()),
            ..World::new(gone(), &[(p1(), page)])
        };
        let job = if answers {
            answer_for(asked.state)
        } else {
            Job::WriteOut(p1())
        };
        let end = world.run(job, None);
        // The net tries only an answer without a conclusion again.
        assert_eq!(end.after.is_none(), waits && answers, "{owner:?}: {end:?}");
        let written = end.after.as_ref().is_some_and(|a| !a.changes.is_empty());
        assert_eq!(written, !waits, "{owner:?}: {end:?}");
        assert_eq!(end.asks_path.is_some(), waits, "{owner:?}: {end:?}");
        assert_eq!((&end.refused, &end.failed), (&None, &None), "{owner:?}");
        let disk = shown_text(&world.disk.lock().expect("no panic"));
        assert_eq!(disk.is_none(), waits, "{owner:?}");
    }
}

#[test]
fn a_page_as_holon_ships_it_has_no_file_until_it_changes() {
    for (page, lines, writes) in [
        (ships(), "one\ntwo", false),
        (ships(), "one\nother", true),
        (ships(), "one", true),
        (p1(), "one\ntwo", true),
    ] {
        let world = World {
            format: &NamedLines,
            ..World::new(gone(), &[(page.clone(), lines)])
        };
        let end = world.run(Job::WriteOut(page.clone()), None);
        let case = format!("{page} {lines:?}: {end:?}");
        assert_eq!((&end.refused, &end.failed), (&None, &None), "{case}");
        let after = end.after.as_ref().expect("no failure");
        assert_eq!(!after.changes.is_empty(), writes, "{case}");
        let disk = shown_text(&world.disk.lock().expect("no panic"));
        assert_eq!(disk.is_some(), writes, "{case}");
    }
}

/// Runs each effect at once and its end too, until none is left. Counts the
/// listings.
fn goes_on(sync: &mut FileSync, event: Event, at: Now, world: &World) -> usize {
    let mut open = VecDeque::from(sync.step(event, at));
    let mut listings = 0;
    while let Some(effect) = open.pop_front() {
        listings += usize::from(matches!(effect.work, Work::Scan { .. }));
        let id = effect.id;
        let end = now(carry_out(effect, world.ports()));
        open.extend(sync.step(Event::Ended(id, end), at));
    }
    listings
}

// Example, not a PBT: the page of each vault is the whole input. The same
// vault without the page says how often a vault is listed at rest.
#[test]
fn a_page_as_holon_ships_it_is_at_rest_and_its_change_writes_the_file() {
    let clock = |s| Now {
        awake: Duration::from_secs(s),
        wall: WallTime(i64::try_from(s).expect("a time") * 1_000),
    };
    let changed = |no| Event::StoreChanged {
        doc: StoreDoc::Global,
        no: ChangeNo(no),
        pages: vec![ships()],
        from_device: false,
    };
    let listings = [false, true].map(|has_page| {
        let world = World {
            format: &NamedLines,
            ..World::new(gone(), &[(ships(), "one\ntwo")])
        };
        let (mut sync, effects) = FileSync::start(Loaded::default(), &NamedLines, clock(0));
        for effect in effects {
            let id = effect.id;
            let end = now(carry_out(effect, world.ports()));
            goes_on(&mut sync, Event::Ended(id, end), clock(0), &world);
        }
        if has_page {
            goes_on(&mut sync, changed(1), clock(0), &world);
        }
        let mut listings = 0;
        for s in 1..=3_600 {
            if sync.next_due().is_some_and(|due| due <= clock(s).awake) {
                listings += goes_on(&mut sync, Event::Due, clock(s), &world);
            }
        }
        assert_eq!(sync.not_at_rest(), None);
        assert_eq!(shown_text(&world.disk.lock().expect("no panic")), None);
        if has_page {
            *world.page_now.lock().expect("no panic") = Some("one\nother");
            *world.changes.lock().expect("no panic") = 2;
            goes_on(&mut sync, changed(2), clock(3_601), &world);
            let disk = shown_text(&world.disk.lock().expect("no panic"));
            assert!(disk.is_some_and(|file| file.text.contains("other")));
        }
        listings
    });
    assert_eq!(listings[1], listings[0], "listings in one hour");
}

// Example, not a PBT: the lines and the side that comes first are the whole
// input.
/// The vault had the file without lines before the first start.
#[test]
fn a_bare_file_of_a_page_as_holon_ships_it_gets_the_lines_without_a_question() {
    const BARE: &str = "page block:ships\n";
    let clock = |s| Now {
        awake: Duration::from_secs(s),
        wall: WallTime(i64::try_from(s).expect("a time") * 1_000),
    };
    let mut wrong = Vec::new();
    for (lines, as_shipped) in [
        ("one\ntwo", true),
        ("one\nother", false),
        ("one\ntwo\nmine", false),
    ] {
        for store_first in [true, false] {
            let world = World {
                format: &NamedLines,
                lands: Some(0),
                page_now: Mutex::new(Some(if store_first { lines } else { "" })),
                ..World::new(text(BARE), &[(ships(), "")])
            };
            let (mut sync, effects) = FileSync::start(Loaded::default(), &NamedLines, clock(0));
            for effect in effects {
                let id = effect.id;
                let end = now(carry_out(effect, world.ports()));
                goes_on(&mut sync, Event::Ended(id, end), clock(0), &world);
            }
            let looks = |sync: &mut FileSync, from: u64| {
                for s in from..from + 120 {
                    if sync.next_due().is_some_and(|due| due <= clock(s).awake) {
                        goes_on(sync, Event::Due, clock(s), &world);
                    }
                }
            };
            looks(&mut sync, 1);
            if !store_first {
                *world.page_now.lock().expect("no panic") = Some(lines);
                *world.changes.lock().expect("no panic") += 1;
                let no = ChangeNo(*world.changes.lock().expect("no panic"));
                let changed = Event::StoreChanged {
                    doc: StoreDoc::Global,
                    no,
                    pages: vec![ships()],
                    from_device: false,
                };
                goes_on(&mut sync, changed, clock(121), &world);
                looks(&mut sync, 122);
            }
            // Lines that Holon does not ship can be a person's own, and the
            // person can have emptied the file.
            let asks = store_first && !as_shipped;
            let file = shown_text(&world.disk.lock().expect("no panic"))
                .expect("a file")
                .text;
            let with_ids = ('l'..)
                .zip(lines.lines())
                .map(|(id, line)| format!("{line} {{{id}}}"));
            let whole = format!("page block:ships\n{}", Vec::from_iter(with_ids).join("\n"));
            let end = if asks { BARE } else { &whole };
            let (notices, open) = (sync.notices(), sync.not_at_rest());
            if &*file != end || notices.is_empty() == asks || (!asks && open.is_some()) {
                wrong.push(format!(
                    "{lines:?}, store first {store_first}: {file:?} {notices:?} {open:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// Example, not a PBT: what a record can say about the last sync is the whole
// input.
#[test]
fn a_bare_file_of_a_page_as_holon_ships_it_is_a_question_only_after_a_sync() {
    const SHIPPED: &str = "page block:ships\none {l}\ntwo {m}";
    let with = |base| FileRecord {
        page: ships(),
        base,
        ..record_at("a.org")
    };
    let read = |text| synced(text, None).base;
    for (record, asks) in [
        (None, false),
        (Some(with(Base::None)), false),
        (Some(with(Base::NotKnown(Reason("damaged".into())))), true),
        (Some(with(read("no page"))), true),
        (Some(with(read(SHIPPED))), true),
    ] {
        let world = World {
            format: &NamedLines,
            lands: Some(0),
            ..World::new(text("page block:ships\n"), &[(ships(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(key("a.org")), record.as_ref());
        let after = end.after.as_ref().expect("no failure");
        let asked = after.changes.iter().any(|change| {
            matches!(change, RecordChange::Record(r)
                if r.refusal.as_ref().is_some_and(|r| r.cause == Cause::Emptied))
        });
        let base = record.map(|r| r.base);
        assert_eq!(asked, asks, "{base:?}: {end:?}");
    }
}

/// The slot is known before the file moves, and a line that got its id from
/// Holon has the place of the new path.
#[test]
fn a_moved_file_keeps_the_ids_of_its_new_lines() {
    let base = "page block:p1\none {l}\ntwo";
    let world = World {
        format: &NamedLines,
        other_files: Mutex::new([(key("a.org"), gone())].into()),
        ..World::new(text(base), &[(p1(), "one\ntwo")])
    };
    let place = |name: &str| EntityUri::block(&format!("place-2-{name}"));
    let id = |name| NewId {
        place: place(name),
        id: EntityUri::block("m"),
        text: TextHash::of("two"),
    };
    let record = FileRecord {
        file: key("old.org"),
        new_ids: vec![id("old")],
        ..synced(base, None)
    };
    let end = world.run(Job::WriteOut(p1()), Some(&record));
    let changes = &end.after.as_ref().expect("no failure").changes;
    let moved = (changes.iter()).find_map(|c| match c {
        RecordChange::Record(r) => Some((&r.file, &r.new_ids)),
        _ => None,
    });
    assert_eq!(moved, Some((&key("a.org"), &vec![id("a")])));
    let calls = world.calls.lock().expect("no panic");
    let at = |name| calls.iter().position(|call| *call == name);
    assert!(at("record").expect("a row") < at("move").expect("a move"));
}

fn p2() -> PageId {
    EntityUri::block("p2")
}

/// SLOTOFOTHERPAGE1987: a text that came off names its own page or another one,
/// and the page of the slot still has the file or lost it. Without a record,
/// the file shows the page or another one.
#[test]
fn a_page_that_stands_again_over_the_file_of_another_one_is_told() {
    // `other`: the inode of another file of the page; the one that Holon wrote
    // had 1.
    for (disk, in_slot, page, other, told) in [
        (BASE, OTHER_PAGE, Some(p1()), None, true),
        (BASE, OTHER_PAGE, Some(p1()), Some(1), false),
        (BASE, OTHER_PAGE, Some(p1()), Some(2), true),
        (BASE, OTHER_PAGE, Some(p2()), None, false),
        (BASE, EDITED, Some(p1()), None, false),
        (BASE, OTHER_PAGE, None, None, true),
        (BASE, OTHER_PAGE, None, Some(1), false),
        (OTHER_PAGE, OTHER_PAGE, None, None, false),
    ] {
        let case = format!("{disk:?} {in_slot:?} {page:?} {other:?}");
        let mut slot = slot_row(BASE);
        slot.old = Base::Known {
            text: BASE.into(),
            stamp: Some(Stamp {
                modified_ns: 0,
                size: 1,
                inode: 1,
            }),
        };
        let other = other.map(|inode| {
            let DiskSeen::Text(mut shown) = text(BASE) else {
                panic!("a text")
            };
            shown.stamp.inode = inode;
            (key("c.org"), DiskSeen::Text(shown))
        });
        let world = World {
            format: &NamedLines,
            slot: Some((slot, in_slot)),
            other_files: Mutex::new(other.into_iter().collect()),
            ..World::new(text(disk), &[(p1(), "one\ntwo")])
        };
        let record = page.map(|page| FileRecord {
            page,
            ..synced(BASE, None)
        });
        let job = Job::TakeSlot(SlotName("slot".into()));
        let plan = now(world.job(job, record.as_ref()).read())
            .expect("a plan")
            .plan;
        let of_page = |n: &&LineNote| matches!(n, LineNote::PutBack { line, .. } if *line == p1());
        let notes = plan.notes.iter().filter(of_page).count();
        assert_eq!(notes, usize::from(told), "{case}: {:?}", plan.notes);
        assert_eq!(plan.notes.len(), notes, "{case}: {:?}", plan.notes);
        assert_eq!(!plan.copies.is_empty(), in_slot == OTHER_PAGE, "{case}");
    }
}

/// A take-in of an older text of the file brought the line `n` and the title
/// `a`, and hangs. The file shows neither of them now.
// Example, not a PBT: the drawn world has the hang; here is the opposite, a
// line that Holon changed or a text that is no newer one.
#[test]
#[ignore = "known red: Keep a typed word when its file goes or hangs at once"]
fn a_line_of_a_take_in_without_an_end_goes_with_the_newer_text() {
    // `alone`: no other file shows the page. Holon made the line `more`, so the
    // page is not exactly the older text.
    // `went`: the newer text was read, and then its file went too.
    for (before, alone, now, went, goes) in [
        (Some(0), true, "one\ntwo\nnew", false, true),
        (Some(0), true, "one\ntwo\nnew\nmore", false, true),
        (Some(0), true, "one\ntwo\nnew word", false, false),
        (Some(0), false, "one\ntwo\nnew\nmore", false, false),
        (Some(1), true, "one\ntwo\nnew\nmore", false, false),
        (None, true, "one\ntwo\nnew\nmore", false, false),
        (Some(0), true, "one\ntwo\nnew\nmore", true, false),
    ] {
        let case = format!("{before:?} alone {alone} went {went} {now:?}");
        let older = format!("{BASE}\nnew {{n}}");
        let mut written = NamedLines
            .parse(&key("a.org"), &older)
            .expect("a page")
            .blocks;
        written.retain(|b| b.block.id == p1() || b.block.id == EntityUri::block("n"));
        written[0].block.set_page(true);
        let begun = Begun {
            written: written.clone(),
            brought: before.map(|saved| (saved, written)),
            ..Begun::default()
        };
        let mark = Some(TakenText::Known(TextHash::of(&older)));
        let mut others = BTreeMap::from([(key("b.org"), gone())]);
        if !alone {
            others.insert(key("d.org"), text(BASE));
        }
        let world = World {
            format: &NamedLines,
            lands: Some(0),
            other_files: Mutex::new(others),
            home: Some(Home {
                file: key("b.org"),
                record: Some(Arc::new(FileRecord {
                    file: key("b.org"),
                    ..synced(BASE, mark)
                })),
            }),
            ..World::new(if went { gone() } else { text(BASE) }, &[(p1(), now)])
        };
        let mut unsure = world.unsure.lock().expect("no panic");
        unsure.beside.push(Arc::new(Mutex::new(begun)));
        drop(unsure);
        let mut job = world.job(Job::TakeIn(key("c.org")), None);
        if !alone {
            job.given.other_files = [key("d.org")].into();
        }
        if went {
            let DiskSeen::Text(shown) = text(BASE) else {
                panic!("a text")
            };
            job.given.read_before = Some(shown);
        }
        let end = super::now(job.finish());
        let applied = world.applied.lock().expect("no panic");
        let deleted = (applied.iter().flat_map(|change| &change.writes))
            .any(|w| matches!(w, BlockWrite::Delete(id) if *id == EntityUri::block("n")));
        assert_eq!(deleted, goes, "{case}: {end:?}");
        let changes = &end.after.as_ref().expect("no failure").changes;
        let stays = changes.iter().any(|c| {
            matches!(c, RecordChange::Notes(notes) if notes.iter().any(|n| {
                matches!(n, crate::record::LineNote::Lacking { lines, .. } if lines.contains(&EntityUri::block("n")))
            }))
        });
        assert_eq!(stays, !goes && !went, "{case}: {changes:?}");
        // The title that the take-in brought gives way without a copy.
        let copies = world.copies.lock().expect("no panic").len();
        assert_eq!(
            copies,
            usize::from(before != Some(0) || !alone || went),
            "{case}"
        );
    }
}
