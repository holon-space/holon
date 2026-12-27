//! COPYNOTICE1987: a line that a person copies with its id into another file
//! becomes a line of its own, and nobody is told.
//!
//! Examples, not a PBT: the draws of the files world have these steps in one
//! run; here the ends of several runs (devices) with the same files are
//! compared.

use super::Step::*;
use super::cases::ORDERS;
use super::cases::carry;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";

type Vault = BTreeMap<String, String>;

fn vault(files: &Files) -> Vault {
    let texts = files.disk.vault_files().into_iter();
    texts
        .map(|name| (name.clone(), files.disk.text(&name).unwrap().to_string()))
        .collect()
}

fn ids(text: &str) -> BTreeSet<String> {
    let lines = read_outline(text).unwrap().lines;
    lines.into_iter().filter_map(|line| line.id).collect()
}

fn each_device() -> impl Iterator<Item = (bool, &'static [usize])> {
    [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|order| (org, order)))
}

/// Devices that see the same copy in another order, running or stopped, write
/// the same id into its file, and the file that the record knows keeps the old
/// one.
#[test]
fn files_each_device_gives_a_copied_line_the_same_id_and_tells_nobody() {
    for (from, to) in [(A, B), (B, A)] {
        for at in [0, 2] {
            let copy = Carry(carry(from, at, to, CarryWhat::Copy));
            let mut ends: BTreeMap<bool, Vault> = BTreeMap::new();
            for (org, order) in each_device() {
                for steps in [
                    &[copy][..],
                    &[copy, Crash(0)],
                    &[Crash(0), copy],
                    &[copy, Go(5), Crash(0)],
                ] {
                    let mut files = Files::new(org, order);
                    let old = files.disk.text(from).unwrap().to_string();
                    let end = files.run(steps);
                    let case = format!("{org} {order:?} {steps:?}\n{}", files.trace.join("\n"));
                    let end = end.unwrap_or_else(|red| panic!("{red:?} {case}"));
                    assert!(end.notices.is_empty(), "{:?} {case}", end.notices);
                    let now = vault(&files);
                    assert_eq!(ids(&now[from]), ids(&old), "{case}");
                    assert!(ids(&now[from]).is_disjoint(&ids(&now[to])), "{case}");
                    let first = ends.entry(org).or_insert_with(|| now.clone());
                    assert_eq!(*first, now, "{case}");
                }
            }
        }
    }
}

/// A person pastes line `at` of a.outline at the end of b.outline, and types
/// `word` behind it.
fn put_copy(files: &mut Files, at: usize, word: Option<&str>) {
    let mut line = files.outline(A).unwrap().lines[at].clone();
    if let Some(word) = word {
        line.text = with_word(&line.text, word);
    }
    let mut other = files.outline(B).unwrap();
    other.lines.push(OutlineLine { depth: 0, ..line });
    let text = text_with(files.disk.text(B).unwrap(), &other);
    files.disk.write_in_place(B, &text);
}

/// The second device sees the file one save later, with more text in the copy.
/// Its store gets the line of the first device before that or after it.
#[test]
fn files_a_copy_that_two_devices_read_at_two_saves_is_one_line() {
    let page = EntityUri::block("p2");
    let mut red = Vec::new();
    for ((org, order), store_first) in each_device().flat_map(|d| [(d, false), (d, true)]) {
        let [mut first, mut second] = [(); 2].map(|()| Files::new(org, order));
        for files in [&mut first, &mut second] {
            files.start();
            files.pass(REST);
        }
        let known = Vec::from_iter(first.store.mem.subtree(&page));
        put_copy(&mut first, 0, None);
        first.pass(REST);
        let line = (first.store.mem.subtree(&page).into_iter())
            .find(|line| known.iter().all(|old| old.block.id != line.block.id))
            .expect("the first device made the copy");
        if !store_first {
            put_copy(&mut second, 0, Some("later"));
            second.pass(REST);
        }
        if !second.store.mem.is_live(&line.block.id) {
            second.store.device = true;
            let create = BlockWrite::Create {
                block: Box::new(line.clone()),
                moved_from: None,
            };
            assert!(matches!(
                second.store.change(&[], &[create]),
                Applied::Done(_)
            ));
        }
        if store_first {
            put_copy(&mut second, 0, Some("later"));
        }
        second.pass(REST);
        let text = line.block.content.clone();
        let shown = second
            .outline(B)
            .unwrap()
            .lines
            .into_iter()
            .map(|line| line.text);
        let shown = Vec::from_iter(shown.filter(|shown| shown.starts_with(&text)));
        if !matches!(&shown[..], [one] if one.contains("later")) {
            red.push(format!(
                "{org} {order:?} store first {store_first}: {shown:?} {:?}",
                second.seen().notices
            ));
        }
    }
    assert!(red.is_empty(), "{} red: {red:#?}", red.len());
}

/// The first start of a new database with these files.
fn first_start(org: bool, order: &[usize], put: impl Fn(&mut Files)) -> Files {
    let mut files = Files::new(org, order);
    put(&mut files);
    files.store = SimStore::default();
    files.start();
    files.pass(REST);
    files
}

/// No record knows which line is the original one: each device takes the same.
#[test]
fn files_each_device_with_a_new_database_keeps_the_id_in_the_same_file() {
    let mut red = BTreeSet::new();
    for at in [0, 2] {
        let mut ends: BTreeMap<bool, Vault> = BTreeMap::new();
        for (org, order) in each_device() {
            let files = first_start(org, order, |files| {
                put_copy(files, at, None);
            });
            let now = vault(&files);
            let case = format!("{at} {org} {order:?}");
            assert!(
                files.seen().notices.is_empty(),
                "{:?} {case}",
                files.seen().notices
            );
            assert!(ids(&now[A]).is_disjoint(&ids(&now[B])), "{case} {now:?}");
            if *ends.entry(org).or_insert_with(|| now.clone()) != now {
                red.insert(format!("{case}: {now:?}"));
            }
        }
    }
    assert!(red.is_empty(), "{} other ends: {red:#?}", red.len());
}

/// The same for a copy of a whole file: one page, and the notice on the same
/// file.
#[test]
fn files_each_device_with_a_new_database_has_the_page_in_the_same_file() {
    let mut ends: BTreeMap<bool, (Vault, String)> = BTreeMap::new();
    let mut red = BTreeSet::new();
    for (org, order) in each_device() {
        let files = first_start(org, order, |files| {
            let text = files.disk.text(A).unwrap().to_string();
            files.disk.create(C, &text);
        });
        let notices = files.seen().notices;
        let case = format!("{org} {order:?}");
        assert_eq!(notices.len(), 1, "{case} {notices:?}");
        let end = (vault(&files), format!("{notices:?}"));
        if *ends.entry(org).or_insert_with(|| end.clone()) != end {
            red.insert(format!("{case}: {}", end.1));
        }
    }
    assert!(red.is_empty(), "{} other ends: {red:#?}", red.len());
}

/// The notice says: remove the id from the second file to make it a new page.
#[test]
fn files_a_copied_file_without_its_page_id_is_a_page_of_its_own() {
    let mut ends: BTreeMap<bool, Vault> = BTreeMap::new();
    for (org, order) in each_device() {
        let mut files = Files::new(org, order);
        let end = files.run(&[CopyFile(A, C)]);
        let case = format!("{org} {order:?}\n{}", files.trace.join("\n"));
        let end = end.unwrap_or_else(|red| panic!("{red:?} {case}"));
        assert_eq!(end.notices.len(), 1, "{:?} {case}", end.notices);
        let old = vault(&files);
        assert_eq!(old[A], old[C], "{case}");
        let mut copy = files.outline(C).unwrap();
        copy.page = None;
        let text = text_with(&old[C], &copy);
        assert_eq!(page_in(&text), None);
        files.disk.write_in_place(C, &text);
        files.pass(REST);
        let (now, seen) = (vault(&files), files.seen());
        assert!(seen.notices.is_empty(), "{:?} {case}", seen.notices);
        assert_eq!(now[A], old[A], "{case}");
        let page = page_in(&now[C]).expect("Holon wrote the id of the page");
        assert!(seen.store.contains_key(&page), "{case}");
        let lines = |text| {
            Vec::from_iter(
                read_outline(text)
                    .unwrap()
                    .lines
                    .into_iter()
                    .map(|l| l.text),
            )
        };
        assert_eq!(lines(&now[C]), lines(&old[A]), "{case}");
        assert!(ids(&now[A]).is_disjoint(&ids(&now[C])), "{case}");
        assert_eq!(
            *ends.entry(org).or_insert_with(|| now.clone()),
            now,
            "{case}"
        );
    }
}

/// "The notice stands as long as both files are there, also after a restart";
/// when the original goes, the copy is the file of the page with its later
/// edits.
#[test]
fn files_an_edited_copy_of_a_file_is_told_after_a_restart_and_takes_the_page_of_a_deleted_one() {
    for (org, order) in each_device() {
        let mut files = Files::new(org, order);
        let steps = [CopyFile(A, C), Rest, Edit(C, Op::Append, 0)];
        let case = format!("{org} {order:?}");
        files
            .run(&steps)
            .unwrap_or_else(|red| panic!("{red:?} {case}"));
        let edited = files.disk.text(C).unwrap().to_string();
        assert_ne!(Some(edited.as_str()), files.disk.text(A), "{case}");
        for stop in [false, true] {
            if stop {
                files.step(Crash(0));
            }
            let end = files.rest().unwrap_or_else(|red| panic!("{red:?} {case}"));
            let what = What::Refused(Cause::SecondFile { home: path(A) });
            let told = Vec::from_iter(end.notices.iter().map(|n| (&n.about, &n.what)));
            assert_eq!(told, [(&About::File(path(C)), &what)], "{case} {stop}");
            assert_eq!(files.disk.text(C), Some(edited.as_str()), "{case} {stop}");
        }
        files.step(DeleteFile(A));
        let end = files.rest().unwrap_or_else(|red| panic!("{red:?} {case}"));
        assert_eq!(files.disk.text(A), None, "{case}");
        let lines = |text: &str| {
            Vec::from_iter(
                read_outline(text)
                    .unwrap()
                    .lines
                    .into_iter()
                    .map(|l| l.text),
            )
        };
        assert_eq!(lines(files.disk.text(C).unwrap()), lines(&edited), "{case}");
        let in_store = &end.store["p1"];
        let texts = Vec::from_iter(in_store.iter().map(|line| line.text.clone()));
        assert!(
            lines(&edited).iter().all(|line| texts.contains(line)),
            "{case} {texts:?}"
        );
        assert_eq!(end.notices, [], "{case}");
    }
}

fn started(org: bool, order: &[usize], steps: &[Step]) -> Files {
    let mut files = Files::new(org, order);
    let end = files.run(steps);
    end.unwrap_or_else(|red| panic!("{red:?} {org} {order:?}"));
    files
}

/// A person pastes line `at` of a.outline two times before the save.
#[test]
fn files_a_line_pasted_twice_in_one_file_has_the_same_two_ids_on_each_device() {
    for word in [None, Some("later")] {
        let mut ends: BTreeMap<bool, Vault> = BTreeMap::new();
        for (org, order) in each_device() {
            let case = format!("{word:?} {org} {order:?}");
            let mut files = started(org, order, &[]);
            let old = vault(&files);
            put_copy(&mut files, 0, None);
            put_copy(&mut files, 0, word);
            files.touched.push(path(B));
            files.pass(REST);
            let (now, notices) = (vault(&files), files.seen().notices);
            assert_eq!(now[A], old[A], "{case}");
            let new = &ids(&now[B]) - &ids(&old[B]);
            assert_eq!(new.len(), 2, "{case} {now:?}");
            assert!(new.is_disjoint(&ids(&now[A])), "{case} {now:?}");
            assert_eq!(notices, [], "{case}");
            let first = ends.entry(org).or_insert_with(|| now.clone());
            assert_eq!(*first, now, "{case}");
        }
    }
}

/// The first copy lives on another page now: the same paste again is one more
/// line, and the first copy stays as it is.
#[test]
fn files_a_line_pasted_again_after_its_copy_moved_has_another_id() {
    for (word, rests) in [None, Some("other")]
        .into_iter()
        .flat_map(|word| [(word, false), (word, true)])
    {
        for (org, order) in each_device() {
            let case = format!("{word:?} rests {rests} {org} {order:?}");
            let mut files = started(org, order, &[NewFile(C, None)]);
            let known = ids(files.disk.text(B).unwrap());
            put_copy(&mut files, 0, None);
            files.touched.push(path(B));
            files.pass(REST);
            let mut from = files.outline(B).unwrap();
            let is_new = |line: &OutlineLine| !known.contains(line.id.as_ref().unwrap());
            let at = from
                .lines
                .iter()
                .position(is_new)
                .expect("the copy has an id");
            let copy = from.lines.remove(at);
            let mut to = files.outline(C).unwrap();
            to.lines.push(copy.clone());
            for (name, outline) in [(B, &from), (C, &to)] {
                let text = text_with(files.disk.text(name).unwrap(), outline);
                files.disk.write_in_place(name, &text);
                files.touched.push(path(name));
            }
            if rests {
                files.pass(REST);
            }
            put_copy(&mut files, 0, word);
            files.touched.push(path(B));
            files.pass(REST);
            let lines = files.outline(C).unwrap().lines;
            let stands = lines.iter().filter(|line| line.id == copy.id);
            let stands = Vec::from_iter(stands.map(|line| &line.text));
            assert_eq!(stands, [&copy.text], "{case}");
            let now = vault(&files);
            let new = &ids(&now[B]) - &known;
            assert_eq!(new.len(), 1, "{case} {now:?}");
            assert!(new.is_disjoint(&ids(&now[A])), "{case} {now:?}");
            assert!(new.is_disjoint(&ids(&now[C])), "{case} {now:?}");
            assert_eq!(files.seen().notices, [], "{case}");
        }
    }
}

/// `time` in which the read of `file` does not end. It goes on when nobody
/// holds it any more.
fn pass_beside_a_hang(files: &mut Files, file: &str, time: Duration) {
    let limit = files.now.awake + time;
    for _ in 0..STEP_GUARD {
        let reads = |call: &Call| matches!(call, Call::Read(at) if at.as_str() == file);
        let read = (files.free_calls().into_iter()).find(|id| files.hub.open_matches(*id, reads));
        if let Some(id) = read {
            let other = files.held.replace(id);
            assert_eq!(other, None, "two reads of {file} at one time");
        } else if !files.go(false) && !files.go_on(limit) {
            return;
        }
    }
    panic!("more than {STEP_GUARD} steps in {time:?}");
}

/// A new database, and two files that nobody can read at first: the read of one
/// hangs, the read of the other fails. The files beside them come in and have
/// the ids; the two are told, and come in later as copies.
fn beside_two_unread_files(whole_files: bool) {
    let names = ["c.outline", "d.outline"];
    for (hangs, fails) in [(A, B), (B, A)] {
        for (org, order) in each_device() {
            let case = format!("{hangs} hangs, {fails} fails, {org} {order:?}");
            let mut files = Files::new(org, order);
            for (name, of) in names.into_iter().zip([A, B]) {
                let text = files.disk.text(of).unwrap().to_string();
                let mut outline = read_outline(&text).unwrap();
                if !whole_files {
                    outline.page = None;
                    outline.title = Some(name.strip_suffix(".outline").unwrap().into());
                    outline.lines.truncate(1);
                }
                let text = text_with(&text, &outline);
                files.disk.create(name, &text);
                if !whole_files {
                    files.ledger.new_files.insert(name.into());
                }
            }
            files.store = SimStore::default();
            files.ledger.unreadable.insert(fails.into());
            let old = vault(&files);
            files.start();
            let start = files.now.awake;
            let has_all = |files: &Files| {
                let now = files.store_view();
                let shown = |name| read_outline(&old[name]).unwrap().lines[0].text.clone();
                let has = |text: String| now.values().flatten().any(|line| line.text == text);
                names.into_iter().all(|name| has(shown(name)))
            };
            while !has_all(&files) {
                assert!(files.now.awake - start < REST, "{case}: nothing comes in");
                pass_beside_a_hang(&mut files, hangs, Duration::from_secs(1));
            }
            let took = files.now.awake - start;
            println!("FIRSTSTART {case}: the others are in after {took:?}");
            assert!(took <= Duration::from_secs(20), "{case}: {took:?}");
            pass_beside_a_hang(&mut files, hangs, Duration::from_secs(60));
            for file in [hangs, fails] {
                let of = |n: &Notice| {
                    n.about == About::File(path(file))
                        && matches!(n.what, What::CannotRead(_) | What::WriteWaits(_))
                };
                let notices = files.seen().notices;
                assert!(notices.iter().any(of), "{case}: {file} {notices:?}");
            }
            let early = vault(&files);
            assert_eq!([&early[A], &early[B]], [&old[A], &old[B]], "{case}");
            files.ledger.unreadable.clear();
            files.held.take().expect("the read still hangs");
            files.pass(REST);
            let (now, notices) = (vault(&files), files.seen().notices);
            for (name, of) in names.into_iter().zip([A, B]) {
                assert_eq!(now[name], early[name], "{case}");
                if whole_files {
                    assert_eq!(now[of], old[of], "{case}");
                    let is = |n: &Notice| {
                        n.about == About::File(path(of))
                            && matches!(&n.what, What::Refused(Cause::SecondFile { home }) if *home == path(name))
                    };
                    assert_eq!(
                        notices.iter().filter(|n| is(n)).count(),
                        1,
                        "{case} {notices:?}"
                    );
                } else {
                    let texts = |text: &str| {
                        let lines = read_outline(text).unwrap().lines.into_iter();
                        Vec::from_iter(lines.map(|line| line.text))
                    };
                    assert_eq!(texts(&now[of]), texts(&old[of]), "{case}");
                    assert!(
                        ids(&now[of]).is_disjoint(&ids(&now[name])),
                        "{case} {now:?}"
                    );
                }
            }
            assert_eq!(
                notices.len(),
                if whole_files { 2 } else { 0 },
                "{case} {notices:?}"
            );
        }
    }
}

#[test]
fn files_a_late_file_of_a_first_start_gets_new_ids_for_the_lines_that_others_have() {
    beside_two_unread_files(false);
}

#[test]
fn files_a_late_file_of_a_first_start_is_the_second_file_of_its_page() {
    beside_two_unread_files(true);
}

/// The notice of c.outline beside a.outline, as the user gets it.
fn says_same_text(files: &Files, case: &str) -> bool {
    let notices = files.core.as_ref().unwrap().notices();
    let [Notice { about, what, .. }] = &notices[..] else {
        panic!("{case}: {notices:?}");
    };
    let What::SecondFile { home, same_text } = what else {
        panic!("{case}: {notices:?}");
    };
    let named = (about, home);
    assert_eq!(named, (&About::File(path(C)), &path(A)), "{case}");
    *same_text
}

/// "You can delete one of them" stands only while it is true, whichever of the
/// two files changes and after a restart.
#[test]
fn files_the_notice_of_a_second_file_says_whether_the_texts_are_the_same() {
    for (org, order) in each_device() {
        let mut files = started(org, order, &[CopyFile(A, C)]);
        let text = files.disk.text(A).unwrap().to_string();
        let mut outline = files.outline(A).unwrap();
        outline.lines[0].text = with_word(&outline.lines[0].text, "later");
        let edited = text_with(&text, &outline);
        assert!(
            says_same_text(&files, "a new copy"),
            "the same text is not told: {org} {order:?}"
        );
        for (name, text) in [(C, &edited), (C, &text), (A, &edited), (C, &edited)] {
            files.disk.write_in_place(name, text);
            files.touched.push(path(name));
            files.pass(REST);
            for restarted in [false, true] {
                if restarted {
                    files.step(Crash(0));
                    files.pass(REST);
                }
                let case = format!("{org} {order:?} {name} {text:?} restarted {restarted}");
                let same = files.disk.text(A) == files.disk.text(C);
                assert_eq!(says_same_text(&files, &case), same, "{case}");
            }
        }
    }
}

/// The person gives the second file of a page an id of its own and leaves the
/// ids of its lines, which stand on the first page: also with other words, and
/// when the first page is a shared one.
#[test]
fn files_a_second_file_with_a_new_page_id_has_lines_of_its_own() {
    let own = "own-page";
    for (shared, edited) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut ends: BTreeMap<bool, Vault> = BTreeMap::new();
        for (org, order) in each_device() {
            let case = format!("shared {shared} edited {edited} {org} {order:?}");
            let steps = [CopyFile(A, C), Rest, Share("p1")];
            let steps = &steps[..if shared { 3 } else { 2 }];
            let mut files = started(org, order, steps);
            let old = files.disk.text(A).unwrap().to_string();
            let page = files.store_view()["p1"].clone();
            let mut outline = files.outline(C).unwrap();
            outline.page = Some(own.into());
            if edited {
                for line in &mut outline.lines {
                    line.text = with_word(&line.text, "other");
                }
            }
            let text = text_with(files.disk.text(C).unwrap(), &outline);
            files.disk.write_in_place(C, &text);
            files.touched.push(path(C));
            files.pass(REST);
            for restarted in [false, true] {
                if restarted {
                    files.step(Crash(0));
                    files.pass(REST);
                }
                let case = format!("{case} restarted {restarted}");
                let (now, seen) = (vault(&files), files.seen());
                assert_eq!(seen.notices, [], "{case}");
                assert_eq!(now[A], old, "the first file changed: {case}");
                assert_eq!(seen.store["p1"], page, "{case}");
                let want = Vec::from_iter(outline.lines.iter().map(|line| &line.text));
                let held = Vec::from_iter(seen.store[own].iter().map(|line| &line.text));
                assert_eq!(held, want, "{case}");
                let shown = files.outline(C).unwrap().lines;
                let shown = Vec::from_iter(shown.iter().map(|line| &line.text));
                assert_eq!(shown, want, "{case}");
                assert!(ids(&now[A]).is_disjoint(&ids(&now[C])), "{case} {now:?}");
                assert_eq!(
                    *ends.entry(org).or_insert_with(|| now.clone()),
                    now,
                    "{case}"
                );
            }
        }
    }
}

/// The person copies a line, deletes the original in Holon while the copy still
/// waits, and Holon writes the file of the copy: the copy stays in its file and
/// becomes the line of its page. That the line lives again is told at most.
#[test]
fn files_a_copy_stays_when_holon_deletes_its_original_and_writes_its_file() {
    let points = [
        (None, [Go(7), Go(0)]),
        (None, [Go(8), Go(0)]),
        (Some("other"), [Go(8), Go(0)]),
        (None, [Wait(5_000), Go(16)]),
        (None, [Wait(5_000), Wait(1_000)]),
    ];
    let mut ends: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut reached = BTreeSet::new();
    for (word, [before, between]) in points {
        for (org, order) in each_device() {
            let mut files = started(org, order, &[]);
            put_copy(&mut files, 0, word);
            files.touched.push(path(B));
            let original = files.outline(A).unwrap().lines[0].text.clone();
            let copy = files.outline(B).unwrap().lines.pop().unwrap().text;
            let shown = |files: &Files, name, text: &str| {
                let lines = files.outline(name).unwrap().lines;
                lines.iter().filter(|line| line.text == text).count()
            };
            let on_page = |files: &Files, page: &str, text: &str| {
                let store = files.seen().store;
                store[page].iter().filter(|line| line.text == text).count()
            };
            let waits = |files: &Files| {
                let rows = files.records.disk.files.iter();
                (rows.filter(|row| row.file == path(B)))
                    .flat_map(|row| row.lines.values())
                    .any(|mark| matches!(mark, LineMark::Waits { was: None, .. }))
            };
            files.step(before);
            let first = waits(&files);
            files.step(Holon("p1", Op::Delete, 0));
            files.step(between);
            let then = waits(&files);
            let deleted = on_page(&files, "p1", &original) == 0;
            if first && then && deleted {
                reached.insert((word, org));
            }
            files.step(Holon("p2", Op::Append, 0));
            for restarted in [false, true] {
                if restarted {
                    files.step(Crash(0));
                }
                files.pass(REST);
                let seen = files.seen();
                let whats = Vec::from_iter(seen.notices.iter().map(|n| &n.what));
                let new = shown(&files, B, &copy);
                let held = on_page(&files, "p2", &copy);
                let old = shown(&files, A, &original);
                let good = (new, held, old) == (1, 1, 0)
                    && matches!(&whats[..], [] | [What::Overruled(Overruled::Life)]);
                let end = format!(
                    "{} waits {first} {then} deleted {deleted}, file {new} page {held} old {old} \
                         told {whats:?} word {word:?} restarted {restarted}",
                    if good { "good" } else { "red" },
                );
                let point = format!("{before:?} {between:?}");
                ends.entry(end).or_default().insert(point);
            }
        }
    }
    for (end, points) in &ends {
        println!("OUTCOME {end}: {points:?}");
    }
    assert!(ends.keys().all(|end| end.starts_with("good")));
    assert_eq!(
        reached.len(),
        4,
        "the write met no waiting copy: {reached:?}"
    );
}
