//! STILLNESS1987: a listing proves that a page has no file, though the text of
//! the page always stood in some file. All moments are run, so nothing is
//! drawn.

use super::Step::*;
use super::*;

const A: &str = "a.outline";
/// Listed before the folder of [`C`].
const B: &str = "b.outline";
/// The new place of page p1. No event tells Holon about it.
const C: &str = "f/a.outline";
/// In the folder that is listed after the one of [`C`].
const G: &str = "g/a.outline";
const D: &str = "d.outline";
/// A file that stays and can be read: without one, the vault counts as emptied
/// and every page stays (ALLREADABLE1987).
const STAYS: Step = NewFile("e.outline", Some("n1"));
const STILL: &str = "    the listing ended, still Ok(true)";
/// Holon hears of the files that the person changed only after this time.
const LATE: Duration = Duration::from_secs(4);

/// What the cases of one test met.
#[derive(Default)]
struct Met {
    runs: usize,
    /// The state that the test is about was there.
    reached: usize,
    /// Holon deleted page p1, and its text stood in a file.
    deleted: usize,
    /// The same, and at rest the page is not in the store or not in its file.
    lost: usize,
    /// Only the judge of the whole vault is not content.
    only_judge: usize,
    panics: usize,
    /// The first of each kind, with its trace.
    first: BTreeMap<&'static str, String>,
    /// The first run that reached the state, and Holon kept the page.
    kept: Option<String>,
}

impl Met {
    /// A panic of the world ends only its own case.
    fn case(&mut self, head: &str, run: impl FnOnce(&mut Self)) {
        let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(self)));
        if let Err(panic) = end {
            let text = (panic.downcast_ref::<String>().cloned())
                .or(panic.downcast_ref::<&str>().map(|s| s.to_string()))
                .expect("a panic has a text");
            self.panics += 1;
            (self.first.entry("a panic")).or_insert(format!("{head}: {text}"));
        }
    }

    fn check(self) {
        let Met {
            runs,
            reached,
            deleted,
            lost,
            only_judge,
            panics,
            first,
            kept,
        } = self;
        let counts = format!(
            "{runs} runs, {reached} reached the state, {deleted} deleted the living page, \
             {lost} of all lost it at rest, {only_judge} red only for the judge, {panics} panics"
        );
        // The runner prints the lines of a green test that begin with `done:`.
        println!("done: STILL {counts}");
        for line in kept.iter().flat_map(|trace| trace.lines()) {
            println!("done: KEPT {line}");
        }
        assert!(reached > 0, "{counts}");
        for (kind, trace) in &first {
            println!("STILL first of {kind}: {trace}");
        }
        assert!(first.is_empty(), "{counts}: {:?}", first.keys());
    }
}

/// Page p1 stood at each of `places` and stands at the last one since a second.
/// Holon knows only that its old path is free, and the listing that proves
/// pages gone waits.
fn proving(org: bool, order: &[usize], places: &[&'static str]) -> Files {
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the start is at rest");
    files.by_folder = true;
    let mut at = A;
    for to in places {
        files.step(Rename(at, to));
        at = to;
    }
    files.touched.retain(|file| file.as_str() == A);
    assert_eq!(files.touched.len(), 1, "Holon hears that {A} went");
    for _ in 0..STEP_GUARD {
        if files
            .hub
            .any_open(|call| matches!(call, Call::List(Scope::Vault, _)))
        {
            return files;
        }
        files.step(Go(1));
    }
    panic!("no listing comes: {:#?}", files.trace);
}

/// The disk stamps the next change with a later time.
fn moment(files: &mut Files) {
    files.go_on(files.now.awake + Duration::from_millis(5));
}

fn lives(files: &Files) -> bool {
    files.store.mem.is_live(&EntityUri::block("p1"))
}

/// Runs `files` to its rest. The text of p1 stands at `at`; `late` are the
/// files of which Holon hears only after [`LATE`].
fn ends(met: &mut Met, mut files: Files, at: &str, late: &[&str], reached: bool, head: &str) {
    assert_eq!(files.page_at(at).as_deref(), Some("p1"), "{head}");
    let until = files.now.awake + LATE;
    let mut deleted = !lives(&files);
    for _ in 0..STEP_GUARD {
        if files.now.awake >= until {
            break;
        }
        files.do_go(1);
        deleted |= !lives(&files);
    }
    assert!(files.now.awake >= until, "{head}: no end");
    files.touched.extend(late.iter().map(|name| path(name)));
    let rest = files.rest();
    let is_there = lives(&files) && files.page_at(at).as_deref() == Some("p1");
    met.runs += 1;
    met.reached += usize::from(reached);
    met.deleted += usize::from(deleted);
    met.lost += usize::from(!is_there);
    let trace = |files: &Files| files.trace.join("\n    ");
    if reached && !deleted && is_there {
        (met.kept).get_or_insert_with(|| format!("{head}\n    {}", trace(&files)));
    }
    let kind = match (deleted, is_there, &rest) {
        (_, false, _) => "lost at rest",
        (true, true, _) => "deleted and back",
        (false, true, Err(_)) => {
            met.only_judge += 1;
            "only the judge"
        }
        (false, true, Ok(_)) => return,
    };
    let broken = rest.err();
    let trace = trace(&files);
    (met.first.entry(kind)).or_insert(format!(
        "{head}, reached {reached}, at rest {broken:?}\n    {trace}\n    store {:?}",
        files.store_view()
    ));
}

const TURNS: [&[usize]; 3] = [&[0], &[LAST], &[0, LAST]];

/// The listing looked at the folder of b.outline. Then the text of the page is
/// saved into this file, in place, and the file where the page stood goes. No
/// folder time shows the first change.
#[test]
fn files_a_page_is_pasted_in_place_into_a_listed_file_while_a_listing_proves_it_gone() {
    let mut met = Met::default();
    for org in [false, true] {
        for order in TURNS {
            for go in 0..=5 {
                for between in 0..=4 {
                    for heard in [false, true] {
                        let head = format!(
                            "org {org}, {order:?}, go {go}, between {between}, heard {heard}"
                        );
                        met.case(&head, |met| {
                            let mut files = proving(org, order, &[C]);
                            files.do_go(go);
                            let listed = |files: &Files, folders: &[&str]| {
                                files.walk.as_ref().is_some_and(|walk| walk == folders)
                            };
                            let first = listed(&files, &[""]);
                            moment(&mut files);
                            let text = files.disk.text(C).unwrap().to_string();
                            // For the judge the page gets this path over page
                            // p2, as by a rename. On the disk both files keep
                            // their names for now.
                            let (disk, heard_of) = (files.disk.clone(), files.touched.clone());
                            files.step(Rename(C, B));
                            assert_eq!(files.page_at(B).as_deref(), Some("p1"), "{head}");
                            files.disk = disk;
                            files.touched = heard_of;
                            files.disk.write_in_place(B, &text);
                            files
                                .trace
                                .push(format!("{B} HAS THE TEXT OF {C}, IN PLACE"));
                            files.do_go(between);
                            let second = listed(&files, &[""]);
                            files.disk.remove(C);
                            files.touched.extend(heard.then(|| path(C)));
                            moment(&mut files);
                            let from = files.trace.len();
                            // The rest of this listing: a folder and the second
                            // look.
                            for _ in 0..40 {
                                if files.walk.is_none() {
                                    break;
                                }
                                files.do_go(1);
                            }
                            let still = files.trace[from..].iter().any(|line| line == STILL);
                            let reached = first && second && still;
                            ends(met, files, B, &[B, C], reached, &head);
                        });
                    }
                }
            }
        }
    }
    met.check();
}

/// A clock with steps of 1 s, as on some network disks. A person saves
/// b.outline, and Holon reads it. In the same second the text of the page is
/// saved into this file, in place, with the same size: only the time of that
/// read says that the stamp proves nothing ("a text that was READ while its
/// file was younger than one clock step is never known", c1-build.md).
#[test]
fn files_a_page_is_pasted_into_a_file_that_was_read_in_the_second_of_its_save() {
    let mut met = Met::default();
    for org in [false, true] {
        for order in TURNS {
            for go in 1..=12 {
                let head = format!("org {org}, {order:?}, go {go}");
                met.case(&head, |met| {
                    let mut files = Files::new(org, order);
                    files.disk.names.coarse = true;
                    files.start();
                    files.rest().expect("the start is at rest");
                    files.by_folder = true;
                    // The next second begins.
                    files.go_on(files.now.awake + Duration::from_secs(1));
                    let of_page = files.disk.text(A).unwrap().to_string();
                    let own = files.disk.text(B).unwrap().to_string();
                    let size = of_page.len().max(own.len());
                    let padded = |text: &str| format!("{text}{}", "\n".repeat(size - text.len()));
                    files.disk.write_in_place(B, &padded(&own));
                    files.touched.push(path(B));
                    let from = files.trace.len();
                    files.do_go(go);
                    let read = format!("Read of {:?}", path(B));
                    let was_read = files.trace[from..].iter().any(|line| line.contains(&read));
                    let before = files.disk.shown(B).unwrap().stamp;
                    // For the judge the page gets this path over page p2, as by
                    // a rename.
                    let (disk, heard_of) = (files.disk.clone(), files.touched.clone());
                    files.step(Rename(A, B));
                    files.disk = disk;
                    files.touched = heard_of;
                    files.disk.write_in_place(B, &padded(&of_page));
                    files
                        .trace
                        .push(format!("{B} HAS THE TEXT OF {A}, IN PLACE"));
                    let same = files.disk.shown(B).unwrap().stamp == before;
                    files.disk.remove(A);
                    files.touched.push(path(A));
                    ends(met, files, B, &[B], was_read && same, &head);
                });
            }
        }
    }
    met.check();
}

/// What stands at the path of the new file when Holon reads it.
#[derive(Debug, Clone, Copy)]
enum Over {
    AnotherPage,
    ATextWithoutAnId,
}

/// The listing found the page at a new path. Before Holon reads this file, the
/// page stands at `back`, and another text at the new path.
fn a_new_file_changes_before_its_read(back: &'static str) {
    let mut met = Met::default();
    for org in [false, true] {
        for order in TURNS {
            for over in [Over::AnotherPage, Over::ATextWithoutAnId] {
                for go in 0..=12 {
                    let head = format!("org {org}, {order:?}, {over:?}, go {go}");
                    met.case(&head, |met| {
                        let mut files = proving(org, order, &[C]);
                        let from = files.trace.len();
                        files.do_go(go);
                        let still = files.trace[from..].iter().any(|line| line == STILL);
                        let listed = (files.walk.iter().flatten()).any(|folder| folder == "f");
                        let reached = still || listed;
                        moment(&mut files);
                        let heard = files.touched.clone();
                        files.step(CopyFile(C, back));
                        files.step(DeleteFile(C));
                        files.step(match over {
                            Over::AnotherPage => Rename(B, C),
                            Over::ATextWithoutAnId => NewFile(C, None),
                        });
                        files.touched = heard;
                        moment(&mut files);
                        ends(met, files, back, &[B, C, back], reached, &head);
                    });
                }
            }
        }
    }
    met.check();
}

#[test]
fn files_a_listed_new_file_changes_before_its_read_and_its_page_is_back_at_the_old_path() {
    a_new_file_changes_before_its_read(A);
}

#[test]
fn files_a_listed_new_file_changes_before_its_read_and_its_page_has_a_third_path() {
    a_new_file_changes_before_its_read(D);
}

/// A program saves another page by a rename in the middle of each listing.
#[test]
fn files_a_deleted_page_goes_though_each_listing_meets_a_save_of_another_page() {
    for org in [false, true] {
        for order in TURNS {
            let mut files = Files::new(org, order);
            files.start();
            files.rest().expect("the start is at rest");
            files.by_folder = true;
            files.step(DeleteFile(A));
            let until = files.now.awake + Duration::from_secs(30);
            let (mut saves, mut saved) = (0, false);
            while lives(&files) && files.now.awake < until {
                files.do_go(1);
                let runs = files.walk.is_some();
                if runs && !saved {
                    let text = files.disk.text(B).unwrap().to_string();
                    files.disk.create(B, &text);
                    saves += 1;
                }
                saved = runs;
            }
            let trace = files.trace.join("\n    ");
            assert!(saves > 0, "{order:?}: no listing met a save\n    {trace}");
            assert!(
                !lives(&files),
                "{order:?}: the page stays after {saves} saves\n    {trace}"
            );
        }
    }
}

/// A person moves the file of the page to another folder and back (an undo, a
/// branch switch) while a listing runs: the folder f is looked at while the
/// page stands in g, and g twice while it stands in f. Both folders have equal
/// names and stamps in both looks, only their times differ ("the folder time
/// the same (equal names and stamps are not enough)", rule of STILLNESS1987).
#[test]
fn files_a_page_goes_to_another_folder_and_back_between_the_two_looks_of_a_listing() {
    let mut met = Met::default();
    for org in [false, true] {
        for order in TURNS {
            for (go, between) in (0..=5).flat_map(|go| (0..=5).map(move |b| (go, b))) {
                let head = format!("org {org}, {order:?}, go {go}, between {between}");
                met.case(&head, |met| {
                    let mut files = proving(org, order, &[C, G]);
                    let listed = |files: &Files, folders: &[&str]| {
                        files.walk.as_ref().is_some_and(|walk| walk == folders)
                    };
                    let heard = files.touched.clone();
                    files.do_go(go);
                    let first = listed(&files, &["", "f"]);
                    moment(&mut files);
                    files.step(Rename(G, C));
                    moment(&mut files);
                    files.do_go(between);
                    let second = listed(&files, &["", "f", "g", "g"]);
                    files.step(Rename(C, G));
                    moment(&mut files);
                    files.touched = heard;
                    ends(met, files, G, &[C, G], first && second, &head);
                });
            }
        }
    }
    met.check();
}

/// A clock with steps of 1 s. Holon knows all files. It starts again in the
/// second in which b.outline was saved, reads it and saves its record. In the
/// same second the text of the page is saved into this file, in place, with the
/// same size. Holon stops, and after the start nobody can read the file: the
/// stamp of the record is no proof that the text is known, so for 60 s the file
/// can have the page (UNREADABLE60-1987).
#[test]
fn files_a_page_is_in_a_file_that_nobody_can_read_after_a_start_and_its_record_is_young() {
    let mut met = Met::default();
    for org in [false, true] {
        for order in TURNS {
            for go in 1..=30 {
                let head = format!("org {org}, {order:?}, go {go}");
                met.case(&head, |met| {
                    let mut files = Files::new(org, order);
                    files.disk.names.coarse = true;
                    files.by_folder = true;
                    let of_page = files.disk.text(A).unwrap().to_string();
                    let own = files.disk.text(B).unwrap().to_string();
                    let size = of_page.len().max(own.len());
                    let padded = |text: &str| format!("{text}{}", "\n".repeat(size - text.len()));
                    files.step(STAYS);
                    files.start();
                    files.rest().expect("the first start is at rest");
                    files.disk.write_in_place(B, &padded(&own));
                    files.step(Crash(0));
                    files.do_go(go);
                    // For the judge the page gets this path over page p2, as by a rename.
                    let disk = files.disk.clone();
                    files.step(Rename(A, B));
                    files.disk = disk;
                    files.disk.write_in_place(B, &padded(&of_page));
                    files.disk.remove(A);
                    files
                        .trace
                        .push(format!("{B} HAS THE TEXT OF {A}, IN PLACE"));
                    let stamp = files.disk.shown(B).unwrap().stamp;
                    let is_young = (files.records.disk.files.iter()).any(|row| {
                        row.file.as_str() == B
                            && row.base_young
                            && matches!(&row.base, Base::Known { stamp: Some(s), .. } if *s == stamp)
                    });
                    files.step(Readable(B, false));
                    files.step(Crash(0));
                    let until = files.now.awake + Duration::from_secs(40);
                    let mut stays = true;
                    for _ in 0..STEP_GUARD {
                        if files.now.awake >= until {
                            break;
                        }
                        files.do_go(1);
                        stays &= lives(&files);
                    }
                    assert!(files.now.awake >= until, "{head}: no end");
                    met.deleted += usize::from(!stays);
                    if !stays {
                        (met.first.entry("gone before 60 s"))
                            .or_insert_with(|| format!("{head}\n    {}", files.trace.join("\n    ")));
                    }
                    files.step(Readable(B, true));
                    ends(met, files, B, &[B], is_young, &head);
                });
            }
        }
    }
    met.check();
}

/// Nobody can read b.outline after a start: a cloud drive left only a
/// placeholder of it. Then the file of page p1 is deleted. `sure`: Holon read
/// b.outline long after its save, so it knows that p1 is not there. Without
/// `placeholder` the file stays readable.
fn a_page_goes_after_a_start(sure: bool, placeholder: bool) {
    let mut met = Met::default();
    for org in [false, true] {
        for order in TURNS {
            for rests in [false, true] {
                let head = format!("org {org}, {order:?}, at rest after the start {rests}");
                met.case(&head, |met| {
                    let mut files = Files::new(org, order);
                    // Without the values that no file can hold: they go to a copy.
                    files.ledger.hidden.clear();
                    for state in [&mut files.store.mem, &mut files.store.saved] {
                        for block in state.blocks.values_mut() {
                            block.properties.remove(hidden());
                        }
                    }
                    if sure {
                        files.now.wall.0 += 10_000;
                        files.disk.names.clock_ns += 10_000_000_000;
                    } else {
                        // The start is in the second of the save.
                        files.disk.names.coarse = true;
                    }
                    files.start();
                    files.rest().expect("the start is at rest");
                    files.step(STAYS);
                    files.rest().expect("the new file is at rest");
                    let stamp = files.disk.shown(B).unwrap().stamp;
                    let reached = (files.records.disk.files.iter()).any(|row| {
                        row.file.as_str() == B
                            && row.base_young != sure
                            && matches!(&row.base, Base::Known { stamp: Some(s), .. } if *s == stamp)
                    });
                    if placeholder {
                        files.step(Placeholder(B, true));
                    }
                    files.step(Crash(0));
                    if rests {
                        files.rest().expect("the second start is at rest");
                    }
                    files.step(DeleteFile(A));
                    let begins = files.now.awake;
                    let until = begins + Duration::from_secs(90);
                    let mut went = None;
                    let mut told_at_start = false;
                    let mut notices = Vec::new();
                    // One notice for each start tells of the files that went before its end.
                    let at_start = What::GoneAtStart { copies: Vec::new() };
                    for _ in 0..STEP_GUARD {
                        if files.now.awake >= until {
                            break;
                        }
                        files.do_go(1);
                        for notice in files.core.as_ref().unwrap().notices() {
                            // It names the copy of a page that is gone at the first look.
                            let names_it = matches!(&notice.what, What::GoneAtStart { copies } if copies.len() == 1);
                            told_at_start |= names_it;
                            let is_due = notice.what == What::NotOnThisDisk
                                || !rests && (notice.what == at_start || sure && names_it);
                            if !is_due && !notices.contains(&notice) {
                                notices.push(notice);
                            }
                        }
                        if went.is_none() && !lives(&files) {
                            went = Some((files.now.awake - begins).as_secs());
                        }
                    }
                    assert!(files.now.awake >= until, "{head}: no end");
                    let has_copy = files.disk.vault_files().iter().any(|name| name.contains(".kept-"));
                    met.runs += 1;
                    met.reached += usize::from(reached);
                    let is_right = match sure {
                        true => {
                            went.is_some_and(|s| s < 20)
                                && has_copy != rests
                                && told_at_start != rests
                                && notices.is_empty()
                        }
                        false => went.is_some_and(|s| (60..80).contains(&s)) && has_copy,
                    };
                    let trace = files.trace.join("\n    ");
                    let told = format!(
                        "{head}, went after {went:?} s, copy {has_copy}, {notices:?}\n    {trace}"
                    );
                    if !is_right {
                        met.first.entry("the wrong time, copy or notice").or_insert(told);
                    } else if reached {
                        met.kept.get_or_insert(told);
                    }
                    files.step(Placeholder("", false));
                    if let Err(red) = files.rest() {
                        met.only_judge += 1;
                        met.first.entry("only the judge").or_insert(format!("{head}: {red:?}"));
                    }
                });
            }
        }
    }
    met.check();
}

/// Assures that a sure record holds back no other page. O4 of the contract: "a
/// history in which no two sides change the same page before a rest, and
/// without a fault, has no notice and no copy". Before the first look after the
/// start: "a whole page or a whole file never goes away without a notice that
/// names it and a kept copy".
#[test]
fn files_a_page_goes_at_once_beside_a_placeholder_with_a_sure_record_after_a_start() {
    a_page_goes_after_a_start(true, true);
}

/// Assures the 60 s and the copy of UNREADABLE60-1987, "same 60 s for the
/// closed folder and the placeholder", when the record is young.
#[test]
fn files_a_page_waits_beside_a_placeholder_with_a_young_record_after_a_start() {
    a_page_goes_after_a_start(false, true);
}

/// Assures that the copy before the first look comes from the start and not
/// from the placeholder: "at the first look after a start, a whole page or a
/// whole file never goes away without a notice that names it and a kept copy".
#[test]
fn files_a_page_that_went_before_the_first_look_has_a_copy_without_a_placeholder() {
    a_page_goes_after_a_start(true, false);
}

/// Assures that a file that Holon refused is read in after its repair, also at
/// the place of another page's file, and that nothing waits then without a
/// notice.
fn a_refused_file_is_repaired(comes: &[Step]) {
    let stays: [&[Step]; 4] = [
        &[Rest],
        &[Rest, Crash(0)],
        &[Rest, Holon("p2", Op::Append, 0), Rest],
        &[Holon("p2", Op::Append, 0), ReadOnly(A, true), Rest],
    ];
    let moments = (0..=12).map(|go| vec![Go(go)]);
    let moments = moments.chain(stays.map(<[Step]>::to_vec));
    let cases = moments.map(|until| {
        [
            comes,
            &[Unparsable(A, true)],
            &until[..],
            &[Unparsable(A, false)],
        ]
        .concat()
    });
    super::cases::in_orders(cases, super::cases::ORDERS.len());
}

/// Assures that a title from Holon, given while the file is refused, reaches
/// the file after its repair: a free one, and one that another file has first.
#[test]
fn files_a_refused_file_takes_its_new_title_after_the_repair() {
    let stops: [&[Step]; 3] = [&[Rest], &[Go(3)], &[Rest, Crash(0), Rest]];
    let cases = stops.into_iter().flat_map(|stop| {
        let broken = |title| {
            let named = [Unparsable(A, true), Rest, Name("p1", title)];
            [&named, stop, &[Unparsable(A, false), Rest]].concat()
        };
        let free = [broken("e"), vec![Called("p1", "e")]].concat();
        let taken = [broken("b"), vec![Name("p2", "e"), Rest, Called("p1", "b")]].concat();
        [free, taken]
    });
    super::cases::in_orders(cases, super::cases::ORDERS.len());
}

#[test]
fn files_a_refused_file_is_repaired() {
    a_refused_file_is_repaired(&[]);
}

#[test]
fn files_a_refused_file_renamed_over_another_is_repaired() {
    a_refused_file_is_repaired(&[Rename(B, A)]);
}

#[test]
fn files_a_refused_file_copied_over_another_is_repaired() {
    a_refused_file_is_repaired(&[CopyFile(B, A)]);
}

#[test]
fn files_a_refused_file_renamed_over_another_before_a_start_is_repaired() {
    a_refused_file_is_repaired(&[Crash(0), Rename(B, A)]);
}

#[test]
fn files_a_refused_file_copied_over_another_before_a_start_is_repaired() {
    a_refused_file_is_repaired(&[Crash(0), CopyFile(B, A)]);
}
