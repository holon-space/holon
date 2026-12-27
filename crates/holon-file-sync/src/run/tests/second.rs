//! A file names a page that another file had.
//!
//! The lists of cases are closed and short, so each test runs all of them in
//! place of drawn ones.

use super::*;
use crate::record::Held;
use crate::record::LineMark;
use crate::record::Refusal;
use crate::record::Row;
use crate::record::Wait;

const BASE: &str = "page block:p1\none {l}\ntwo {m}";
const EDITED: &str = "page block:p1\none {l}\nother {m}";
/// Another page, and nobody can read its lines.
const DAMAGED: &str = "page block:p2\ntorn";
const LESS: &str = "page block:p1\none {l}";
/// The text of the open write: Holon has one line more.
const WRITTEN: &str = "page block:p1\none {l}\ntwo {m}\nthree {n}";
const OTHER_PAGE: &str = "page block:p2\nq {q}";

fn p2() -> PageId {
    EntityUri::block("p2")
}

fn key(path: &str) -> FileKey {
    FileKey::parse(path).expect("a path")
}

fn home() -> FileKey {
    key("home.org")
}

fn record_at(path: FileKey, page: PageId, base: &str) -> FileRecord {
    FileRecord {
        file: path,
        page,
        ..synced(base, None)
    }
}

/// The record of a file that was refused as the second one, with this text.
fn second_with(text: &str) -> FileRecord {
    FileRecord {
        base: Base::None,
        store: None,
        refusal: Some(Refusal {
            cause: Cause::SecondFile { home: home() },
            saw: Some(TextHash::of(text)),
            names: BTreeSet::new(),
            page: None,
        }),
        ..synced("", None)
    }
}

fn open_at(path: FileKey) -> OpenWrite {
    OpenWrite {
        change: FileChange::Exchange {
            path,
            expect: shown(BASE),
            text: WRITTEN.into(),
        },
        ..exchange(BASE, WRITTEN)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Own {
    New,
    HasPage,
    HadOther,
    Second {
        edited: bool,
    },
    /// Refused while its home could not be read.
    Unread,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Old {
    NotKnown,
    Gone,
    GoneWithOpenWrite,
    HasPage,
    NamesOther,
    NotReadable,
}

fn changes(end: &JobEnd) -> &[RecordChange] {
    &end.after.as_ref().expect("no failure").changes
}

fn records(changes: &[RecordChange]) -> Vec<&FileRecord> {
    (changes.iter())
        .filter_map(|c| match c {
            RecordChange::Record(r) => Some(&**r),
            _ => None,
        })
        .collect()
}

/// The text of each line, by its id.
fn lines_of(text: &str) -> BTreeMap<String, String> {
    (text.lines().skip(1))
        .map(|line| {
            let (text, id) = line.split_once(" {").expect("a line with its id");
            (id.trim_end_matches('}').to_string(), text.to_string())
        })
        .collect()
}

#[test]
fn each_file_that_names_a_page_of_another_one_gets_one_decision_and_no_line_goes_without_a_word() {
    let mut taken = [0; 4];
    let owns = [
        Own::New,
        Own::HasPage,
        Own::HadOther,
        Own::Second { edited: false },
        Own::Second { edited: true },
        Own::Unread,
    ];
    let olds = [
        Old::NotKnown,
        Old::Gone,
        Old::GoneWithOpenWrite,
        Old::HasPage,
        Old::NamesOther,
        Old::NotReadable,
    ];
    let whys = [
        None,
        Some(WhyNoFile::Going { at: home() }),
        Some(WhyNoFile::Replaced {
            by: p2(),
            at: home(),
        }),
        Some(WhyNoFile::GoneWithNews),
    ];
    for own in owns {
        for old in olds {
            // The net knows no other home for the page of a record.
            if own == Own::HasPage && old != Old::NotKnown {
                continue;
            }
            for why in &whys {
                for alone in [false, true] {
                    for text_now in [BASE, EDITED, LESS, WRITTEN] {
                        for page in ["one\ntwo", "one\ntwo\nthree", "one\nholon"] {
                            let case =
                                format!("{own:?} {old:?} {why:?} {alone} {text_now:?} {page:?}");
                            check(
                                own,
                                old,
                                why.clone(),
                                alone,
                                text_now,
                                page,
                                &case,
                                &mut taken,
                            );
                        }
                    }
                }
            }
        }
    }
    assert!(taken.iter().all(|n| *n > 0), "{taken:?}");
}

#[allow(clippy::too_many_arguments)]
fn check(
    own: Own,
    old: Old,
    why: Option<WhyNoFile>,
    alone: bool,
    text_now: &'static str,
    page: &'static str,
    case: &str,
    taken: &mut [usize; 4],
) {
    let record = match own {
        Own::New => None,
        Own::HasPage => Some(synced(BASE, None)),
        Own::HadOther => Some(record_at(file(), p2(), OTHER_PAGE)),
        Own::Second { edited } => {
            Some(second_with(if edited { "an older text" } else { text_now }))
        }
        Own::Unread => Some(FileRecord {
            home_unread: true,
            waits: vec![Wait {
                row: Row::OnDisk(home()),
                held: Held::Unreadable,
            }],
            ..second_with(text_now)
        }),
    };
    let old_record = FileRecord {
        open_write: (old == Old::GoneWithOpenWrite).then(|| open_at(home())),
        owes: [Owed::Rows].into(),
        ..record_at(home(), p1(), BASE)
    };
    let old_disk = match old {
        Old::NotKnown => None,
        Old::Gone | Old::GoneWithOpenWrite => Some(gone()),
        Old::HasPage => Some(text(BASE)),
        Old::NamesOther => Some(text(OTHER_PAGE)),
        Old::NotReadable => Some(DiskSeen::Unreadable(Reason("in use".into()))),
    };
    let row = why.map(|why| NoFile {
        page: p1(),
        store: matches!(why, WhyNoFile::Replaced { .. })
            .then(|| synced(BASE, None).store)
            .flatten(),
        why,
        base: synced(BASE, None).base,
        base_file: home(),
        lines: Default::default(),
        state: None,
    });
    let world = || World {
        format: &MarkedLines,
        lands: Some(0),
        no_file: row.clone(),
        home: old_disk.is_some().then(|| Home {
            file: home(),
            record: Some(Arc::new(old_record.clone())),
        }),
        other_files: Mutex::new([(home(), old_disk.clone().unwrap_or_else(gone))].into()),
        alone,
        ..World::new(text(text_now), &[(p1(), page)])
    };
    let planned = world();
    let plan = now(planned.job(Job::TakeIn(file()), record.as_ref()).read())
        .expect("a plan")
        .plan;
    let world = world();
    let end = world.run(Job::TakeIn(file()), record.as_ref());
    let [new] = records(changes(&end))[..] else {
        panic!("{case}: no decision is saved: {end:?}")
    };
    assert_eq!((&new.file, &new.page), (&file(), &p1()), "{case}");

    let was_second = matches!(own, Own::Second { .. });
    let left = matches!(old, Old::Gone | Old::GoneWithOpenWrite | Old::NamesOther);
    let gets_page = match old {
        Old::HasPage | Old::NotReadable => false,
        _ => !was_second || alone,
    };
    let mut also = Vec::new();
    if gets_page && left {
        also.push(RecordChange::End {
            file: home(),
            page: p1(),
        });
    }
    if own == Own::HadOther {
        also.push(RecordChange::NoFile(NoFile {
            page: p2(),
            why: WhyNoFile::Replaced {
                by: p1(),
                at: file(),
            },
            base: synced(OTHER_PAGE, None).base,
            base_file: file(),
            store: synced(OTHER_PAGE, None).store,
            lines: Default::default(),
            state: None,
        }));
    }
    if gets_page && row.is_some() {
        also.push(RecordChange::EndNoFile(p1()));
    }
    let others: Vec<_> = (changes(&end).iter())
        .filter(|c| !matches!(c, RecordChange::Record(_) | RecordChange::Notes(_)))
        .filter(|c| !is_empty_row(c))
        .cloned()
        .collect();
    assert_eq!(others, also, "{case}");

    if !gets_page {
        taken[0] += 1;
        let refusal = new.refusal.as_ref().expect(case);
        assert_eq!(refusal.cause, Cause::SecondFile { home: home() }, "{case}");
        assert_eq!(new.base, Base::None, "{case}");
        assert_eq!(plan.act, Act::Nothing, "{case}");
        assert!(end.kept.is_empty(), "{case}");
        let on_disk = Wait {
            row: Row::OnDisk(home()),
            held: match old {
                Old::HasPage => Held::Text(TextHash::of(BASE)),
                Old::NamesOther => Held::Text(TextHash::of(OTHER_PAGE)),
                Old::NotReadable => Held::Unreadable,
                _ => Held::Nothing,
            },
        };
        let its_record = Wait {
            row: Row::Record(home()),
            held: old_record.synced().into(),
        };
        let next_home = Wait {
            row: Row::Page(p1()),
            held: Held::Nothing,
        };
        let waits = if old == Old::NotReadable {
            vec![on_disk]
        } else if old == Old::NotKnown {
            vec![on_disk, next_home]
        } else {
            vec![on_disk, its_record]
        };
        assert_eq!(new.waits, waits, "{case}");
        let unread = old == Old::NotReadable && !was_second;
        assert_eq!(new.home_unread, unread, "{case}");
        return;
    }
    assert_eq!((&new.refusal, &new.open_write), (&None, &None), "{case}");
    assert!(!new.home_unread, "{case}");
    assert!(
        matches!(&new.base, Base::Known { text, .. } if **text == *text_now),
        "{case}: {new:?}"
    );
    // A copy with the text of the last sync is as good as the file itself.
    let renamed = left && (!was_second || text_now == BASE);
    if left {
        assert_eq!(new.owes.contains(&Owed::Rows), renamed, "{case}");
    }

    let before = lines_of(&page_text(page));
    let shown = lines_of(text_now);
    let after: BTreeMap<String, String> = (page_after(page, &plan).into_iter())
        .map(|(id, (_, text))| (id, text))
        .collect();
    let copies: Vec<_> = copies(&plan).into_iter().map(lines_of).collect();
    // A first part of the text of an open write is a write that stopped: no
    // line goes, and the next write completes the file at its new path.
    if old == Old::GoneWithOpenWrite && renamed && text_now == LESS {
        taken[3] += 1;
        assert_eq!(
            (&after, &copies[..], &plan.notes[..]),
            (&before, &[][..], &[][..]),
            "{case}"
        );
        let next = || World {
            format: &MarkedLines,
            ..World::new(text(text_now), &[(p1(), page)])
        };
        // The new name of the file is taken in before the write.
        assert_eq!(new.base_file, Some(home()), "{case}");
        let named = next().run(Job::TakeIn(file()), Some(new));
        let [named] = records(changes(&named))[..] else {
            panic!("{case}: the new name is not taken in: {named:?}")
        };
        let next = next();
        next.run(Job::WriteOut(p1()), Some(named));
        let file_now = shown_text(&next.disk.lock().expect("no panic"));
        let file_now = file_now.map(|shown| lines_of(&shown.text));
        assert_eq!(file_now, Some(before), "{case}");
        return;
    }
    let kept = |id: &str, text: &str| copies.iter().any(|c| c.get(id).is_some_and(|t| t == text));
    let moved = !was_second
        && (row.as_ref()).is_some_and(|row| matches!(row.why, WhyNoFile::Replaced { .. }));
    let has_base = renamed || moved || own == Own::HasPage;
    for (id, value) in &before {
        let last = lines_of(BASE).get(id).cloned();
        let put_back = LineNote::PutBack {
            line: EntityUri::block(id),
            seen: TextHash::of(value),
        };
        assert_eq!(
            plan.notes.contains(&put_back),
            has_base && last.is_some() && !shown.contains_key(id) && after.contains_key(id),
            "{case}: {:?}",
            plan.notes
        );
        if !after.contains_key(id) {
            assert!(
                has_base && last.as_ref() == Some(value) && !shown.contains_key(id),
                "{case}: the line {id} goes"
            );
            taken[1] += 1;
        }
    }
    // An old value goes only with a common text that has it.
    let common = has_base || row.is_some() && (!was_second || text_now == BASE);
    let is_old = |id: &str, value: &str| {
        common && lines_of(BASE).get(id).is_some_and(|v| v == value)
            || old == Old::GoneWithOpenWrite
                && renamed
                && lines_of(WRITTEN).get(id).is_some_and(|v| v == value)
    };
    for (id, value) in before.iter().chain(&shown) {
        let stays = after.get(id) == Some(value) || !after.contains_key(id);
        assert!(
            stays || is_old(id, value) || kept(id, value),
            "{case}: {value:?} of the line {id} goes without a copy: {plan:?}"
        );
    }
    if old == Old::GoneWithOpenWrite && renamed && text_now == WRITTEN {
        let three = |lines: &BTreeMap<String, String>| lines.contains_key("n");
        assert_eq!(
            three(&after),
            three(&before),
            "{case}: the deletion of Holon is undone"
        );
    }
    if was_second && !common {
        taken[2] += 1;
        assert!(
            shown.iter().all(|(id, v)| after.get(id) == Some(v)),
            "{case}"
        );
    }
}

// All cases: each text that a refused copy of a deleted page can have.
#[test]
fn a_file_brings_a_deleted_page_back_only_with_a_text_of_its_own_and_a_note() {
    let texts = [BASE, EDITED, LESS, WRITTEN];
    // Beside the record of its old path, or after another file took that path.
    for (text_now, replaced) in texts.into_iter().flat_map(|t| [(t, false), (t, true)]) {
        let world = || World {
            format: &MarkedLines,
            home: (!replaced).then(|| Home {
                file: home(),
                record: Some(Arc::new(record_at(home(), p1(), BASE))),
            }),
            no_file: replaced.then(|| NoFile {
                page: p1(),
                why: WhyNoFile::Replaced {
                    by: p2(),
                    at: home(),
                },
                base: synced(BASE, None).base,
                base_file: home(),
                store: synced(BASE, None).store,
                lines: Default::default(),
                state: None,
            }),
            other_files: Mutex::new([(home(), gone())].into()),
            alone: true,
            lacking: Some(|_| LineNow::Deleted),
            lands: Some(0),
            ..World::new(text(text_now), &[])
        };
        let copy = (!replaced).then(|| second_with(text_now));
        let job = Job::TakeIn(file());
        let world_now = world();
        let plan = now(world_now.job(job.clone(), copy.as_ref()).read())
            .expect("a plan")
            .plan;
        let back = text_now != BASE;
        assert_eq!(
            plan.act != Act::Nothing,
            back,
            "{text_now:?} {replaced}: {plan:?}"
        );
        let life = LineNote::Overruled {
            line: p1(),
            what: Overruled::Life,
        };
        assert_eq!(
            plan.notes,
            Vec::from_iter(back.then_some(life)),
            "{text_now:?} {replaced}"
        );
        let end = world().run(job, copy.as_ref());
        let [new] = records(changes(&end))[..] else {
            panic!("{text_now:?} {replaced}: no decision is saved: {end:?}")
        };
        assert_eq!(
            (&new.file, &new.page, &new.refusal),
            (&file(), &p1(), &None)
        );
        if back {
            continue;
        }
        let next = World {
            format: &MarkedLines,
            lacking: Some(|_| LineNow::Deleted),
            ..World::new(text(text_now), &[])
        };
        next.run(Job::WriteOut(p1()), Some(new));
        assert_eq!(*next.disk.lock().expect("no panic"), gone());
    }
}

fn page_text(page: &str) -> String {
    let lines: Vec<String> = (page.lines().zip(["l", "m", "n"]))
        .map(|(line, id)| format!("{line} {{{id}}}"))
        .collect();
    format!("page block:p1\n{}", lines.join("\n"))
}

/// The files of a vault, and what the net knows of them.
#[derive(Clone, Default)]
struct Vault {
    disk: BTreeMap<FileKey, &'static str>,
    records: BTreeMap<FileKey, FileRecord>,
    rows: BTreeMap<PageId, NoFile>,
}

const PAGES: [(&str, &str); 2] = [("block:p1", "one\ntwo"), ("block:p2", "q")];

impl Vault {
    fn look(&self, file: &FileKey) -> DiskSeen {
        self.disk.get(file).map_or_else(gone, |t| text(t))
    }

    /// The page goes to the front: the store of a test shows the first one.
    fn take_in(&mut self, name: &str) -> JobEnd {
        let path = key(name);
        let named = MarkedLines
            .parse(&path, self.disk[&path])
            .expect("a page")
            .page
            .expect("a name");
        let home = (self.records.values())
            .find(|r| r.page == named && r.file != path && !r.only_refused())
            .cloned();
        let (page, lines) = PAGES
            .into_iter()
            .find(|(page, _)| *page == named.as_str())
            .expect("a page of the store");
        let page = PageId::parse(page).expect("an id");
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            no_file: self.rows.get(&page).cloned(),
            other_files: Mutex::new(
                home.iter()
                    .map(|r| (r.file.clone(), self.look(&r.file)))
                    .collect(),
            ),
            home: home.map(|r| Home {
                file: r.file.clone(),
                record: Some(Arc::new(r)),
            }),
            ..World::new(self.look(&path), &[(page, lines)])
        };
        let end = world.run(Job::TakeIn(path.clone()), self.records.get(&path));
        assert!(end.kept.is_empty(), "{end:?}");
        assert_eq!(world.applied.lock().expect("no panic").len(), 0, "{end:?}");
        for change in changes(&end).to_vec() {
            match change {
                RecordChange::Record(r) => {
                    self.records.insert(r.file.clone(), (*r).clone());
                }
                RecordChange::End { file, page } => {
                    let ended = self.records.remove(&file).expect("a record ends once");
                    assert_eq!(ended.page, page);
                }
                RecordChange::NoFile(row) => {
                    self.rows.insert(row.page.clone(), row);
                }
                RecordChange::EndNoFile(page) => {
                    self.rows.remove(&page).expect("a row ends once");
                }
                row if is_empty_row(&row) => {}
                other => panic!("{other:?}"),
            }
        }
        end
    }
}

#[test]
fn after_two_renames_in_a_row_each_page_has_its_own_file() {
    for order in [["third.org", "other.org"], ["other.org", "third.org"]] {
        let mut vault = Vault {
            disk: [(key("third.org"), OTHER_PAGE), (key("other.org"), BASE)].into(),
            records: [
                record_at(key("notes.org"), p1(), BASE),
                record_at(key("other.org"), p2(), OTHER_PAGE),
            ]
            .map(|r| (r.file.clone(), r))
            .into(),
            rows: BTreeMap::new(),
        };
        for name in order {
            vault.take_in(name);
        }
        let homes: Vec<_> = (vault.records.values())
            .map(|r| (r.file.as_str(), r.page.as_str(), &r.refusal))
            .collect();
        assert_eq!(
            homes,
            [
                ("other.org", "block:p1", &None),
                ("third.org", "block:p2", &None)
            ],
            "{order:?}"
        );
        assert!(vault.rows.is_empty(), "{order:?}: {:?}", vault.rows);
    }
}

#[test]
fn a_copy_that_lacks_a_line_and_is_edited_takes_the_page_without_its_loss() {
    const COPY: &str = "page block:p1\nanother {l}";
    let mut vault = Vault {
        disk: [(home(), BASE), (key("copy.org"), LESS)].into(),
        records: [(home(), record_at(home(), p1(), BASE))].into(),
        rows: BTreeMap::new(),
    };
    vault.take_in("copy.org");
    let second = vault.records[&key("copy.org")].clone();
    assert!(second.refusal.is_some());
    let world = World {
        format: &MarkedLines,
        lands: Some(0),
        alone: true,
        home: Some(Home {
            file: home(),
            record: Some(Arc::new(vault.records[&home()].clone())),
        }),
        other_files: Mutex::new([(home(), gone())].into()),
        ..World::new(text(COPY), &[(p1(), "one\ntwo")])
    };
    let job = Job::TakeIn(key("copy.org"));
    let plan = now(world.job(job, Some(&second)).read())
        .expect("a plan")
        .plan;
    let lines: Vec<_> = (page_after("one\ntwo", &plan).into_values())
        .map(|(_, text)| text)
        .collect();
    assert_eq!(lines, ["another", "two"], "a line of the page went");
    assert_eq!(copies(&plan), [BASE]);
}

/// So the net may not ask again before one of the two rows of the waits
/// changes.
#[test]
fn a_copy_that_is_alone_stays_refused_beside_a_damaged_text_at_its_home() {
    for own in [LESS, "page block:p1\nanother one {l}"] {
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            alone: true,
            home: Some(Home {
                file: home(),
                record: Some(Arc::new(record_at(home(), p1(), BASE))),
            }),
            other_files: Mutex::new([(home(), text(DAMAGED))].into()),
            ..World::new(text(own), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(file()), Some(&second_with(LESS)));
        let [copy] = records(changes(&end))[..] else {
            panic!("{own}: no decision is saved: {end:?}")
        };
        let refusal = copy.refusal.as_ref().expect("a refusal");
        assert_eq!(refusal.cause, Cause::SecondFile { home: home() }, "{own}");
        let rows: Vec<_> = copy.waits.iter().map(|w| w.row.clone()).collect();
        assert_eq!(rows, [Row::OnDisk(home()), Row::Record(home())], "{own}");
    }
}

/// The home of a refused copy went, and the net can know a third file by now.
#[test]
fn a_refused_copy_waits_on_the_home_of_now_and_on_what_its_job_saw() {
    let third = key("third.org");
    for now_third in [
        None,
        Some(gone()),
        Some(text(OTHER_PAGE)),
        Some(text(BASE)),
        Some(DiskSeen::Unreadable(Reason("in use".into()))),
    ] {
        for now_old in [gone(), text(OTHER_PAGE)] {
            let case = format!("{now_third:?} {now_old:?}");
            let old = shown_text(&now_old).map(|_| record_at(home(), p2(), OTHER_PAGE));
            let its = now_third
                .as_ref()
                .map(|_| record_at(third.clone(), p1(), BASE));
            let disk: BTreeMap<_, _> = (now_third.clone().map(|disk| (third.clone(), disk)))
                .into_iter()
                .chain([(home(), now_old)])
                .collect();
            let known = [&old, &its].map(Option::as_ref);
            let held = |row: &Row| match row {
                Row::OnDisk(file) => Held::on_disk(&disk[file]),
                Row::Record(file) => (known.iter().flatten().find(|r| r.file == *file))
                    .and_then(|r| r.synced())
                    .into(),
                Row::Page(page) if now_third.is_none() && *page == p1() => Held::Nothing,
                other => panic!("{case}: {other:?}"),
            };
            let mut copy = second_with(LESS);
            for _ in 0..2 {
                let world = World {
                    format: &MarkedLines,
                    lands: Some(0),
                    // As the net gives it: without a third file the old home.
                    home: Some(match its.clone() {
                        Some(record) => Home {
                            file: third.clone(),
                            record: Some(Arc::new(record)),
                        },
                        None => Home {
                            file: home(),
                            record: old.clone().map(Arc::new),
                        },
                    }),
                    other_files: Mutex::new(disk.clone()),
                    ..World::new(text(LESS), &[(p1(), "one\ntwo")])
                };
                let end = world.run(Job::TakeIn(file()), Some(&copy));
                let [new] = records(changes(&end))[..] else {
                    panic!("{case}: no decision is saved: {end:?}")
                };
                let named = if now_third.is_some() {
                    third.clone()
                } else {
                    home()
                };
                let cause = new.refusal.as_ref().map(|r| &r.cause);
                assert_eq!(cause, Some(&Cause::SecondFile { home: named }), "{case}");
                assert!(!new.waits.is_empty(), "{case}");
                let for_page = new.waits.iter().any(|w| w.row == Row::Page(p1()));
                assert_eq!(for_page, now_third.is_none(), "{case}: {:?}", new.waits);
                for wait in &new.waits {
                    assert_eq!(wait.held, held(&wait.row), "{case}: {wait:?}");
                }
                assert!(copy.waits.is_empty() || copy.waits == new.waits, "{case}");
                copy = new.clone();
            }
        }
    }
}

#[test]
fn an_open_write_on_a_free_path_makes_the_file_again_only_with_a_proof() {
    let moved = Stamp {
        inode: 7,
        ..shown(BASE).stamp
    };
    let slots = [
        SlotSeen::Stamp(shown(BASE).stamp),
        SlotSeen::SecondName(shown(BASE).stamp),
        SlotSeen::Stamp(moved),
        SlotSeen::Empty,
        SlotSeen::Unreadable(Reason("in use".into())),
    ];
    let new = FileChange::New {
        path: file(),
        text: WRITTEN.into(),
    };
    let remove = FileChange::Remove {
        path: file(),
        expect: shown(BASE),
    };
    for in_slot in slots {
        for change in [open_at(file()).change, new.clone(), remove.clone()] {
            for base in [synced(BASE, None).base, Base::None] {
                for alone in [false, true] {
                    let case = format!("{in_slot:?} {change:?} {base:?} {alone}");
                    let record = FileRecord {
                        base: base.clone(),
                        open_write: Some(OpenWrite {
                            change: change.clone(),
                            ..open_at(file())
                        }),
                        ..synced(BASE, None)
                    };
                    let world = World {
                        format: &MarkedLines,
                        in_slot: in_slot.clone(),
                        alone,
                        ..World::new(gone(), &[(p1(), "one\ntwo\nthree")])
                    };
                    let end = world.run(Job::WriteOut(p1()), Some(&record));
                    let file_now = shown_text(&world.disk.lock().expect("no panic"));
                    assert_eq!(file_now.is_some(), alone, "{case}");
                    assert_eq!(changes(&end).is_empty(), !alone, "{case}");
                }
            }
        }
    }
}

/// The two files change while the job reads: no decision joins a text from
/// before with one from after.
#[test]
fn a_decision_uses_texts_that_two_files_had_at_one_moment() {
    let world = World {
        format: &MarkedLines,
        lands: Some(0),
        home: Some(Home {
            file: home(),
            record: Some(Arc::new(record_at(home(), p1(), BASE))),
        }),
        other_files: Mutex::new([(home(), text(BASE))].into()),
        then: Mutex::new([(text(EDITED), gone())].into()),
        ..World::new(text(BASE), &[(p1(), "one\ntwo")])
    };
    let end = world.run(Job::TakeIn(file()), None);
    let [new] = records(changes(&end))[..] else {
        panic!("{end:?}")
    };
    assert_eq!(new.refusal, None, "the old text of the home was used");
    assert!(matches!(&new.base, Base::Known { text, .. } if **text == *EDITED));
    let seen = &end.after.as_ref().expect("no failure").seen;
    assert!(seen.contains(&(home(), gone())), "{seen:?}");
}

/// A crash after the store change leaves only the record of the old path.
#[test]
fn a_rename_marks_the_record_whose_base_it_uses() {
    let world = World {
        format: &MarkedLines,
        lands: Some(0),
        home: Some(Home {
            file: home(),
            record: Some(Arc::new(record_at(home(), p1(), BASE))),
        }),
        other_files: Mutex::new([(home(), gone())].into()),
        ..World::new(text(EDITED), &[(p1(), "one\ntwo")])
    };
    world.run(Job::TakeIn(file()), None);
    let mark = |file| RecordChange::Mark {
        file,
        text: TakenText::Known(TextHash::of(EDITED)),
        old_title: None,
    };
    let saved = world.saved.lock().expect("no panic");
    assert_eq!(saved[..], [mark(file()), mark(home())]);
}

/// The file of p2, which Holon had not written since the line `m` went to p1,
/// gets the text of p1 without `m`. PATHISNOPAGE1987: the file of p2 can be at
/// another path and show `m`, so no job deletes it before a listing. The job
/// after that is
/// `a_page_without_a_file_forgets_a_line_that_its_new_file_deletes`.
#[test]
fn a_line_stays_while_the_page_that_lost_its_path_can_still_show_it() {
    let of_p2 = record_at(file(), p2(), "page block:p2\nq {q}\ntwo {m}");
    let world = World {
        format: &MarkedLines,
        lands: Some(0),
        home: Some(Home {
            file: home(),
            record: Some(Arc::new(record_at(home(), p1(), BASE))),
        }),
        other_files: Mutex::new([(home(), gone())].into()),
        ..World::new(text(LESS), &[(p1(), "one\ntwo")])
    };
    let end = world.run(Job::TakeIn(file()), Some(&of_p2));
    let applied = world.applied.lock().expect("no panic");
    let mut writes = applied.iter().flat_map(|c| &c.writes);
    assert!(
        !writes.any(|w| *w == BlockWrite::Delete(EntityUri::block("m"))),
        "{applied:?}"
    );
    assert_eq!(end.forgot, []);
    let [new] = records(changes(&end))[..] else {
        panic!("{end:?}")
    };
    let waits = Wait {
        row: Row::NoFile(p2()),
        held: Held::Unreadable,
    };
    assert!(new.waits.contains(&waits), "{new:?}");
}

// Example, not a PBT: how the store change ends is the whole input.
#[test]
fn a_page_without_a_file_forgets_a_line_that_its_new_file_deletes() {
    let of_p1 = record_at(file(), p1(), BASE);
    let row = NoFile {
        page: p1(),
        why: WhyNoFile::GoneWithNews,
        base: of_p1.base.clone(),
        base_file: file(),
        lines: BTreeMap::new(),
        store: of_p1.store.clone(),
        state: None,
    };
    let marked = NoFile {
        lines: BTreeMap::from([(EntityUri::block("m"), LineMark::Copy)]),
        ..row.clone()
    };
    for (lands, lost) in [(Some(0), false), (Some(0), true), (None, false)] {
        let world = World {
            format: &MarkedLines,
            lands,
            apply_is_lost: lost,
            no_file: Some(row.clone()),
            ..World::new(text(LESS), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(file()), None);
        let saved = world.saved.lock().expect("no panic");
        let case = format!("{lands:?} {lost}: {saved:?}");
        assert!(
            saved.contains(&RecordChange::NoFile(marked.clone())),
            "{case}"
        );
        let (forgot, back) = match lands {
            Some(_) => (vec![marked.clone()], BTreeSet::new()),
            None => (Vec::new(), BTreeSet::from([p1()])),
        };
        assert_eq!(end.forgot_rows, forgot, "{case}");
        assert_eq!(end.take_back_rows, back, "{case}");
    }
}

/// A program that saves the file all the time ends the job without a decision,
/// and the net starts it again.
#[test]
fn a_job_ends_without_a_change_when_its_file_changes_in_each_round() {
    for changes_seen in 0..=READ_ROUNDS {
        let texts = |n: usize| [BASE, EDITED][n % 2];
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            home: Some(Home {
                file: home(),
                record: Some(Arc::new(record_at(home(), p1(), BASE))),
            }),
            other_files: Mutex::new([(home(), gone())].into()),
            then: Mutex::new(
                (1..=changes_seen)
                    .map(|n| (text(texts(n)), gone()))
                    .collect(),
            ),
            ..World::new(text(BASE), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(file()), None);
        if changes_seen == READ_ROUNDS {
            assert!(end.failed.is_some() && end.after.is_none(), "{end:?}");
            assert_eq!(world.calls.lock().expect("no panic")[..], [""; 0]);
            continue;
        }
        let [new] = records(changes(&end))[..] else {
            panic!("{changes_seen}: {end:?}")
        };
        assert!(
            matches!(&new.base, Base::Known { text, .. } if **text == *texts(changes_seen)),
            "{changes_seen}: {new:?}"
        );
    }
}

/// The store has the edit, and only the marks say so. The file has the last
/// word of the person, and an edit in Holon since the stop is kept.
#[test]
fn an_edit_that_is_undone_after_a_stop_in_a_rename_goes_from_the_page() {
    for own in [None, Some(record_at(file(), p2(), OTHER_PAGE))] {
        let old = record_at(home(), p1(), BASE);
        let world = |now_in_file, old: &FileRecord, page| World {
            format: &MarkedLines,
            lands: Some(0),
            home: Some(Home {
                file: home(),
                record: Some(Arc::new(old.clone())),
            }),
            other_files: Mutex::new([(home(), gone())].into()),
            ..World::new(text(now_in_file), &[(p1(), page)])
        };
        let stopped = World {
            apply_is_lost: true,
            ..world(EDITED, &old, "one\ntwo")
        };
        let end = stopped.run(Job::TakeIn(file()), own.as_ref());
        assert!(end.after.is_none(), "{end:?}");
        let (mut own, mut old) = (own, old);
        for change in &stopped.saved.lock().expect("no panic")[..] {
            let RecordChange::Mark { file, text, .. } = change else {
                panic!("{change:?}")
            };
            for record in own.iter_mut().chain([&mut old]) {
                if record.file == *file {
                    record.being_taken_in = Some(*text);
                }
            }
        }
        for (page, kept) in [("one\nother", false), ("one\nthird", true)] {
            let after = world(BASE, &old, page);
            let plan = now(after.job(Job::TakeIn(file()), own.as_ref()).read())
                .expect("a plan")
                .plan;
            assert_eq!(!copies(&plan).is_empty(), kept, "{own:?}: {plan:?}");
            let Act::Store(change) = &plan.act else {
                assert!(kept, "{own:?}: {plan:?}");
                continue;
            };
            let two = Some(holon_api::Value::String("two".into()));
            let undone = |w: &BlockWrite| matches!(w, BlockWrite::SetField { field: BlockWriteField::Content, value, .. } if *value == two);
            assert!(change.writes.iter().any(undone), "{own:?}: {plan:?}");
        }
    }
}

/// The user takes a file back from the trash after Holon let its page go.
#[test]
fn a_file_that_comes_back_for_a_page_that_went_brings_all_its_lines() {
    for why in [WhyNoFile::Going { at: file() }, WhyNoFile::GoneWithNews] {
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            no_file: Some(NoFile {
                page: p1(),
                why: why.clone(),
                base: synced(BASE, None).base,
                base_file: file(),
                store: None,
                lines: Default::default(),
                state: None,
            }),
            ..World::new(text(BASE), &[])
        };
        let end = world.run(Job::TakeIn(file()), None);
        let applied = world.applied.lock().expect("no panic");
        let made: Vec<_> = (applied.iter().flat_map(|change| &change.writes))
            .map(|write| match write {
                BlockWrite::Create { block, .. } => block.block.id.as_str(),
                other => panic!("{why:?}: {other:?}"),
            })
            .collect();
        assert_eq!(made, ["block:p1", "block:l", "block:m"], "{why:?}: {end:?}");
        let [new] = records(changes(&end))[..] else {
            panic!("{why:?}: {end:?}")
        };
        assert_eq!(new.refusal, None, "{why:?}");
        assert!(changes(&end).contains(&RecordChange::EndNoFile(p1())));
    }
}

/// The user has not answered yet if the page may go, and its file comes back.
// Example, not a PBT: one row and one page are the whole input.
#[test]
fn a_file_that_comes_back_while_the_user_is_asked_keeps_the_page() {
    let world = World {
        format: &MarkedLines,
        lands: Some(0),
        no_file: Some(NoFile {
            page: p1(),
            why: WhyNoFile::GoneWithNews,
            base: synced(BASE, None).base,
            base_file: file(),
            store: None,
            lines: Default::default(),
            state: Some(TextHash::of("the page as asked about")),
        }),
        ..World::new(text(BASE), &[(p1(), "one\nother")])
    };
    let end = world.run(Job::TakeIn(file()), None);
    let applied = world.applied.lock().expect("no panic");
    let deletes = (applied.iter().flat_map(|change| &change.writes))
        .any(|write| matches!(write, BlockWrite::Delete(_)));
    assert!(!deletes, "{applied:?}: {end:?}");
    assert!(
        changes(&end).contains(&RecordChange::EndNoFile(p1())),
        "{end:?}"
    );
}

/// The question about the emptied file is asked under its new name, and each
/// of its ends still knows the last common text.
#[test]
fn a_renamed_file_that_lost_all_its_lines_is_asked_about_at_its_new_path() {
    const EMPTIED: &str = "page block:p1\n";
    let world = |now_in_file| World {
        format: &MarkedLines,
        lands: Some(0),
        home: Some(Home {
            file: home(),
            record: Some(Arc::new(record_at(home(), p1(), BASE))),
        }),
        other_files: Mutex::new([(home(), gone())].into()),
        ..World::new(text(now_in_file), &[(p1(), "one\ntwo")])
    };
    let asked = world(EMPTIED);
    let end = asked.run(Job::TakeIn(file()), None);
    assert!(asked.applied.lock().expect("no panic").is_empty());
    let [
        RecordChange::Record(refused),
        RecordChange::End { file: ended, page },
    ] = changes(&end)
    else {
        panic!("{end:?}")
    };
    assert_eq!((ended, page), (&home(), &p1()));
    assert_eq!((&refused.file, &refused.page), (&file(), &p1()));
    assert_eq!(refused.base, synced(BASE, None).base);
    let cause = refused.refusal.as_ref().map(|r| &r.cause);
    assert_eq!(cause, Some(&Cause::Emptied));

    let Job::Answer(asked, answer) = rewrite(refused) else {
        unreachable!()
    };
    let accept = Answer {
        choice: Choice::AcceptRemoval,
        ..answer
    };
    for (job, now_in_file, left) in [
        (Job::Answer(asked, accept), EMPTIED, 0),
        (Job::TakeIn(file()), BASE, 2),
    ] {
        let world = World {
            home: None,
            ..world(now_in_file)
        };
        let plan = now(world.job(job.clone(), Some(refused)).read())
            .expect("a plan")
            .plan;
        assert_eq!(page_after("one\ntwo", &plan).len(), left, "{plan:?}");
        let end = world.run(job, Some(refused));
        let [new] = records(changes(&end))[..] else {
            panic!("{end:?}")
        };
        assert_eq!(new.refusal, None, "{end:?}");
        assert!(matches!(&new.base, Base::Known { text, .. } if **text == *now_in_file));
    }
}

// Example, not a PBT: one state of the file. `twice` turns the waits round.
#[test]
fn a_second_file_that_cannot_be_read_still_waits_for_both_rows_of_the_home() {
    let waits = [Row::OnDisk(home()), Row::Record(home())].map(|row| Wait {
        row,
        held: Held::Text(TextHash::of(BASE)),
    });
    let record = FileRecord {
        waits: waits.to_vec(),
        ..second_with(BASE)
    };
    let world = World::new(
        DiskSeen::Unreadable(Reason("in use".into())),
        &[(p1(), "one\ntwo")],
    );
    let plan = now(world.job(Job::TakeIn(file()), Some(&record)).read())
        .expect("a plan")
        .plan;
    assert_eq!(plan.marks.waits, waits);
}

/// All pairs of what the look and the job read of the page id.
#[test]
fn a_text_that_names_another_page_than_the_look_decides_nothing() {
    const NO_ID: &str = "one {l}\ntwo {m}";
    let page = |text: &str| MarkedLines.parse(&file(), text).ok()?.page;
    let mut decided = [0; 2];
    for (look, now_text) in [NO_ID, BASE, OTHER_PAGE]
        .iter()
        .flat_map(|look| [NO_ID, BASE, OTHER_PAGE].map(|now| (*look, now)))
    {
        for own in [None, Some(p1()), Some(p2())] {
            let case = format!("{look:?} {now_text:?} {own:?}");
            let world = World {
                format: &MarkedLines,
                lands: Some(0),
                look: Some(look),
                ..World::new(text(now_text), &[(p1(), "one\ntwo"), (p2(), "q")])
            };
            let record = own.clone().map(|page| record_at(file(), page, "old text"));
            let same = page(look).or(own.clone()) == page(now_text).or(own);
            let end = world.run(Job::TakeIn(file()), record.as_ref());
            assert_eq!(changes(&end).is_empty(), !same, "{case}: {end:?}");
            assert_eq!(end.seen, Some(text(now_text)), "{case}");
            if !same {
                let calls = world.calls.lock().expect("no panic").clone();
                assert!(calls.is_empty(), "{case}: {calls:?}");
            }
            decided[usize::from(same)] += 1;
        }
    }
    assert!(decided.iter().all(|n| *n > 0), "{decided:?}");
    // The record names the page as before, but another file can have the id.
    const LOST_ID: &str = "page\none {l}\ntwo {m}";
    for (look, waits) in [(BASE, true), (LOST_ID, false)] {
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            look: Some(look),
            ..World::new(text(LOST_ID), &[(p1(), "one\ntwo")])
        };
        let end = world.run(Job::TakeIn(file()), Some(&record_at(file(), p1(), BASE)));
        assert_eq!(changes(&end).is_empty(), waits, "{look:?}: {end:?}");
        assert_eq!(end.seen, Some(text(LOST_ID)), "{look:?}");
    }
}

/// All cases of what the net knows when a slot has a text without the page id:
/// it is an edit of the page only when no other file has the id.
#[test]
fn a_text_without_an_id_in_a_slot_is_an_edit_only_of_a_page_without_another_file() {
    const EDIT: &str = "page\none {l}\nedit {m}";
    let page = [(p1(), "one\ntwo")];
    for (look, alone) in [(BASE, true), (BASE, false), (EDIT, true), (EDIT, false)] {
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            look: Some(look),
            alone,
            slot: Some((slot_row(BASE), EDIT)),
            ..World::new(text(BASE), &page)
        };
        let job = Job::TakeSlot(SlotName("slot".into()));
        let end = world.run(job, Some(&record_at(file(), p1(), BASE)));
        let case = format!("{look:?} {alone}: {end:?}");
        let read = shown(EDIT);
        let not_known = (look == BASE).then_some((read.stamp, TextHash::of(&read.text)));
        assert_eq!(end.slot_lost_id, not_known, "{case}");
        assert_eq!(changes(&end).is_empty(), not_known.is_some(), "{case}");
        let calls = world.calls.lock().expect("no panic");
        assert_eq!(
            calls.contains(&"apply"),
            look == EDIT && alone,
            "{case}, {calls:?}"
        );
        assert_eq!(
            end.kept.len(),
            usize::from(look == EDIT && !alone),
            "{case}"
        );
    }
}

/// The file gets its page id between the last look and the job.
#[test]
fn a_page_that_a_file_gets_after_its_look_has_one_file() {
    const NO_ID: &str = "one {l}\ntwo {m}";
    for (look, renamed) in [
        (NO_ID, true),
        (OTHER_PAGE, true),
        (NO_ID, false),
        (OTHER_PAGE, false),
    ] {
        let case = format!("{look:?} {renamed}");
        let old = if renamed { text(BASE) } else { gone() };
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            other_files: Mutex::new([(home(), old)].into()),
            ..World::new(text(look), &[(p1(), "one\ntwo"), (p2(), "q")])
        };
        let loaded = Loaded {
            files: (renamed.then(|| record_at(home(), p1(), BASE)))
                .into_iter()
                .collect(),
            ..Loaded::default()
        };
        let mut ms = 0;
        let (mut sync, due) = FileSync::start(loaded.clone(), &MarkedLines, at(ms));
        let mut take_ins = 0;
        let hangs = settle_with(&mut sync, due, &world, &mut ms, |work| {
            if *work != Work::Job(Job::TakeIn(file())) {
                return;
            }
            take_ins += 1;
            if take_ins == 1 {
                *world.disk.lock().expect("no panic") = text(BASE);
                world
                    .other_files
                    .lock()
                    .expect("no panic")
                    .insert(home(), gone());
            }
        });
        assert!(hangs.is_none(), "{case}");
        let mut pages: BTreeMap<FileKey, PageId> = (loaded.files.into_iter())
            .map(|r| (r.file, r.page))
            .collect();
        for change in world.saved.lock().expect("no panic").iter() {
            match change {
                RecordChange::Record(r) => {
                    pages.insert(r.file.clone(), r.page.clone());
                }
                RecordChange::End { file, .. } => {
                    pages.remove(file);
                }
                _ => {}
            }
        }
        assert_eq!(pages, [(file(), p1())].into(), "{case}");
        // The second one finds the old file gone since its look. It takes
        // nothing in, because a placeholder can stand for that file.
        let old_file_went = renamed && look == OTHER_PAGE;
        assert_eq!(take_ins, 2 + usize::from(old_file_went), "{case}");
    }
}

/// The net gives a job the memory of the page that the last look named. The
/// user sees otherwise: the old word of the file in place of the newer one of
/// Holon.
#[test]
fn a_text_of_another_page_than_the_look_changes_nothing() {
    let mut changed = 0;
    for in_file in [BASE, EDITED, LESS] {
        for in_store in ["one {l}\ntwo {m}", "one {l}\nnewer {m}", "two {m}"] {
            for record in [None, Some(record_at(file(), p2(), OTHER_PAGE))] {
                for look_named in [Some(p2()), None] {
                    let world = World {
                        home: look_named.is_none().then(|| Home {
                            file: home(),
                            record: Some(Arc::new(record_at(home(), p1(), BASE))),
                        }),
                        look: look_named.as_ref().map(|_| OTHER_PAGE),
                        other_files: Mutex::new(BTreeMap::from([(home(), gone())])),
                        ..World::new(text(in_file), &[(p1(), in_store), (p2(), "q {q}")])
                    };
                    let end = world.run(Job::TakeIn(file()), record.as_ref());
                    let applied = !world.applied.lock().expect("no panic").is_empty();
                    let what =
                        format!("{in_file:?} {in_store:?} {record:?} {look_named:?} {end:?}");
                    if look_named.is_none() {
                        changed += usize::from(applied);
                        assert!(!changes(&end).is_empty(), "{what}");
                        continue;
                    }
                    assert!(!applied && end.kept.is_empty(), "{what}");
                    assert_eq!(end.after, Some(After::default()), "{what}");
                    assert!(world.saved.lock().expect("no panic").is_empty(), "{what}");
                    // The next job hears of the page of this text.
                    let named = end.names.get(&TextHash::of(in_file));
                    assert_eq!(named, Some(&Names::Page(Some(p1()))), "{what}");
                }
            }
        }
    }
    assert!(changed > 0, "no job changed the store");
}

/// When the person takes the line out of the file and gives it to Holon.
#[derive(Debug, Clone, Copy, PartialEq)]
enum GivenAt {
    View,
    Lock,
    /// The job reads a slot: the file lost the line before that.
    Slot,
}

/// The last sync has `two`. The job reads the file, then the line goes from the
/// file and Holon gets the same line. `next` is the look after that.
fn given_to_holon(job: Job, at: GivenAt, file_text: &'static str, left: &str, given: &'static str) {
    let case = format!("{job:?} {at:?} {file_text:?} {given:?}");
    let before = "one\ntwo";
    let typed = Some((text(left), given));
    let mut world = World {
        format: &MarkedLines,
        lands: Some(0),
        ..World::new(text(file_text), &[(p1(), before)])
    };
    match at {
        GivenAt::View => world.typed = Mutex::new(typed.into_iter().collect()),
        GivenAt::Lock => {
            world.stale = Mutex::new(STALE_TRIES);
            world.typed_at_lock = Mutex::new(typed);
        }
        GivenAt::Slot => {
            world.slot = Some((slot_row(BASE), file_text));
            world.person_types(typed);
        }
    }
    let last = record_at(file(), p1(), BASE);
    let end = world.run(job, Some(&last));
    assert_eq!(end.failed, None, "{case}");
    assert!(world.page_now.lock().expect("no panic").is_some(), "{case}");
    let after = end.after.as_ref().map(|after| records(&after.changes));
    let known = match after.as_deref() {
        Some([.., new]) => (*new).clone(),
        _ => last,
    };
    let write = end.opened.as_ref().and_then(|r| r.open_write.as_ref());
    let on_disk = match write.map(|write| &write.change) {
        Some(FileChange::Exchange { text, .. }) => &**text,
        _ => left,
    };
    let next = World {
        format: &MarkedLines,
        lands: Some(0),
        ..World::new(text(on_disk), &[(p1(), given)])
    };
    let next_end = next.run(Job::TakeIn(file()), Some(&known));
    let applied = [&world, &next].map(|w| w.applied.lock().expect("no panic").clone());
    let landed = match at {
        GivenAt::View | GivenAt::Slot => &applied[..],
        // The store refused the first ones.
        GivenAt::Lock => &[applied[0][STALE_TRIES..].to_vec(), applied[1].clone()],
    };
    let went = (landed.iter().flatten().flat_map(|change| &change.writes))
        .any(|write| matches!(write, BlockWrite::Delete(id) if *id != p1()));
    let word = given.lines().last().expect("a line");
    let kept = [&world, &next]
        .iter()
        .any(|w| (w.copies.lock().expect("no panic").iter()).any(|copy| copy.contains(word)));
    assert!(!went || kept, "{case}: {end:?} then {next_end:?}");
}

/// The file is read before the store, so a line that is equal in both can have
/// gone from the file before Holon got it.
fn given_while_the_job_waits(job: Job, at: GivenAt) {
    let added = "page block:p1\none {l}\ntwo {m}\nthree {n}";
    given_to_holon(job.clone(), at, EDITED, LESS, "one\nother");
    given_to_holon(job, at, added, BASE, "one\ntwo\nthree");
}

#[test]
fn a_word_that_goes_from_the_file_to_holon_during_a_take_in_stands() {
    given_while_the_job_waits(Job::TakeIn(file()), GivenAt::View);
}

#[test]
fn a_word_that_goes_from_the_file_to_holon_during_a_write_stands() {
    given_while_the_job_waits(Job::WriteOut(p1()), GivenAt::View);
}

#[test]
fn a_word_that_goes_from_the_file_to_holon_beside_its_slot_stands() {
    given_while_the_job_waits(Job::TakeSlot(SlotName("slot".into())), GivenAt::Slot);
}

#[test]
fn a_word_that_goes_from_the_file_to_holon_before_the_lock_stands() {
    given_to_holon(
        Job::TakeIn(file()),
        GivenAt::Lock,
        EDITED,
        LESS,
        "one\nother",
    );
    let both = "page block:p1\nnew {l}\nother {m}";
    let left = "page block:p1\nnew {l}";
    given_to_holon(Job::TakeIn(file()), GivenAt::Lock, both, left, "one\nother");
}

/// The second look is for the one job that finds the lines equal: the next one
/// reads the file once.
#[test]
fn a_file_that_does_not_change_is_read_two_times_only_when_its_lines_became_equal() {
    for job in [Job::TakeIn(file()), Job::WriteOut(p1())] {
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            ..World::new(text(EDITED), &[(p1(), "one\nother")])
        };
        let last = record_at(file(), p1(), BASE);
        let end = world.run(job.clone(), Some(&last));
        let [new] = records(changes(&end))[..] else {
            panic!("{job:?}: {end:?}")
        };
        assert_eq!(known_text(&new.base).as_deref(), Some(EDITED), "{job:?}");
        assert_eq!(*world.own_reads.lock().expect("no panic"), 2, "{job:?}");
        let again = world.run(job.clone(), Some(new));
        assert!(again.failed.is_none(), "{job:?}: {again:?}");
        assert_eq!(*world.own_reads.lock().expect("no panic"), 3, "{job:?}");
    }
}

/// The page has each text of the file as soon as the job read it, and the file
/// has the next one then.
#[test]
fn a_job_ends_without_a_change_when_the_page_follows_its_file_in_each_round() {
    let file_text = |n: usize| [EDITED, "page block:p1\none {l}\nthird {m}"][n % 2];
    let page_text = |n: usize| ["one\nother", "one\nthird"][n % 2];
    for changes_seen in 0..=READ_ROUNDS {
        let typed = (0..changes_seen).map(|n| (text(file_text(n + 1)), page_text(n)));
        let last = (text(file_text(changes_seen)), page_text(changes_seen));
        let world = World {
            format: &MarkedLines,
            lands: Some(0),
            typed: Mutex::new(typed.chain([last]).collect()),
            ..World::new(text(EDITED), &[(p1(), "one\ntwo")])
        };
        let record = record_at(file(), p1(), BASE);
        let end = world.run(Job::TakeIn(file()), Some(&record));
        let reads = *world.own_reads.lock().expect("no panic");
        if changes_seen == READ_ROUNDS {
            assert!(end.failed.is_some() && end.after.is_none(), "{end:?}");
            assert_eq!(world.calls.lock().expect("no panic")[..], [""; 0]);
            assert_eq!(reads, 2 * READ_ROUNDS);
            continue;
        }
        let [new] = records(changes(&end))[..] else {
            panic!("{changes_seen}: {end:?}")
        };
        assert_eq!(
            known_text(&new.base).as_deref(),
            Some(file_text(changes_seen)),
            "{changes_seen}"
        );
        assert_eq!(reads, 2 * (changes_seen + 1), "{changes_seen}");
    }
}
