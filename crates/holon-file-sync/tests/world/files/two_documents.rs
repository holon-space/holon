//! A page with a document of its own beside one of the global document. The
//! examples are whole input spaces: two ways, two orders of the saves.

use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::types::ChangeNo;

use super::*;

/// The name of each case and its run.
type Cases = Vec<(String, Box<dyn FnOnce(&str)>)>;

fn everywhere(files: &Files) -> Vec<String> {
    let views = [files.store_view(), files.files_view()];
    let lines = views
        .into_iter()
        .flat_map(|view| view.into_values().flatten());
    let copies = files
        .disk
        .names
        .keys()
        .filter_map(|name| files.disk.text(name));
    lines
        .map(|line| line.text)
        .chain(copies.map(|text| text.to_string()))
        .collect()
}

/// The carried word stands somewhere, and a person hears of a line that did not
/// arrive on its new page.
fn nothing_went(files: &mut Files, word: &str, to: &str, case: &str) {
    files.pass(REST);
    files.adopt();
    let seen = files.seen();
    println!(
        "TWODOCS {case}: store {:?} files {:?} notices {:?}",
        seen.store, seen.files, seen.notices
    );
    let trace = files.trace.join("\n");
    assert!(
        everywhere(files).iter().any(|text| text.contains(word)),
        "{case}: {word} went\n{trace}"
    );
    let shows = |view: &View| {
        view.get(to)
            .is_some_and(|page| page.iter().any(|line| line.text.contains(word)))
    };
    let arrived = shows(&files.store_view()) && shows(&files.files_view());
    assert!(
        arrived || !seen.notices.is_empty(),
        "{case}: nobody hears of {word}\n{trace}"
    );
    let quiet = seen.jobs <= judge::MOST_JOBS || seen.one_job_each;
    assert!(
        quiet,
        "{case}: {} jobs in the last 180 s\n{trace}",
        seen.jobs
    );
}

/// The line arrived without a notice, or it stands on its old page in Holon and
/// one notice names it, both files and the page that cannot be read.
fn waits_with_one_notice(files: &Files, lines: &[Block], shared: &str, case: &str) {
    let trace = files.trace.join("\n");
    let holds = |page: &str| {
        let page = files.store.mem.subtree(&EntityUri::block(page));
        page.iter().any(|stored| stored.block.id == lines[0].id)
    };
    let notices = files.seen().notices;
    println!(
        "ENDOFWAIT {case}: old {} new {} {notices:?}",
        holds("p1"),
        holds("p2")
    );
    if holds("p2") {
        assert!(
            !holds("p1") && notices.is_empty(),
            "{case}: {notices:?}\n{trace}"
        );
        return;
    }
    assert!(holds("p1"), "{case}: the line left its old page\n{trace}");
    let [
        Notice {
            about: About::Line(line),
            what: What::CannotRead(Reason(why)),
            ..
        },
    ] = &notices[..]
    else {
        panic!("{case}: not one notice: {notices:?}\n{trace}");
    };
    let unread = if shared == "p1" {
        "a.outline"
    } else {
        "b.outline"
    };
    let names = format!("from a.outline to b.outline, and Holon cannot read the page of {unread} ");
    assert!(
        *line == lines[0].id && why.contains(&names),
        "{case}: {notices:?}\n{trace}"
    );
}

/// The carried lines stand on their new page in Holon and in the files, and no
/// notice is left.
fn arrives_now(mut files: Files, lines: &[Block], case: &str) {
    files.pass(REST);
    let trace = files.trace.join("\n");
    for (name, view) in [("Holon", files.store_view()), ("files", files.files_view())] {
        for line in lines {
            let there = view
                .get("p2")
                .is_some_and(|page| page.iter().any(|l| l.text.contains(&line.content)));
            assert!(
                there,
                "{case}: {name} has no {} there: {view:?}\n{trace}",
                line.content
            );
        }
    }
    let notices = files.seen().notices;
    assert!(
        notices.is_empty(),
        "{case}: a notice stays: {notices:?}\n{trace}"
    );
}

/// Assures that a line that a person cuts from a page and pastes into a page of
/// another document is never lost, in the files and in Holon.
#[test]
fn files_a_line_carried_between_two_documents_is_not_lost() {
    let mut red = Vec::new();
    // `LAST`: the save of the records ends before the save of the second
    // document.
    for (org, order) in [(false, 0), (false, LAST), (true, 0), (true, LAST)] {
        for shared in ["p1", "p2"] {
            for way in [
                "paste first",
                "cut first",
                "cut first, late paste",
                "in Holon",
            ] {
                let case = format!("org {org}, order {order}, shared {shared}, {way}");
                let end = check::silent(|| {
                    let mut files = Files::new(org, &[order]);
                    files
                        .run(&[Step::Share(shared)])
                        .expect("the start is green");
                    let word = files.store_view()["p1"][1].text.clone();
                    match way {
                        "in Holon" => {
                            let line = files.store.mem.subtree(&EntityUri::block("p1"))[2]
                                .block
                                .clone();
                            let to = EntityUri::block("p2");
                            let block =
                                Block::new_text(EntityUri::block("l90"), to.clone(), line.content);
                            let place = Place {
                                parent: to,
                                after: None,
                            };
                            let block = Box::new(StoredBlock { block, place });
                            files
                                .holon(&[BlockWrite::Delete(line.id)])
                                .expect("it is deleted");
                            files
                                .holon(&[BlockWrite::Create {
                                    block,
                                    moved_from: None,
                                }])
                                .expect("it is made");
                        }
                        _ => files.step(Step::Carry(Carried {
                            from: "a.outline",
                            at: 1,
                            to: "b.outline",
                            to_at: 0,
                            what: CarryWhat::CutWithAllBelow,
                            paste_first: way == "paste first",
                            between: if way == "cut first, late paste" {
                                40
                            } else {
                                0
                            },
                            typed: None,
                        })),
                    }
                    nothing_went(&mut files, &word, "p2", &case);
                });
                if let Err(panic) = end {
                    let why = panic.downcast_ref::<String>().cloned();
                    red.push(format!(
                        "{case}: {}",
                        why.unwrap_or_else(|| "a panic".into())
                    ));
                }
            }
        }
    }
    assert!(red.is_empty(), "{}", red.join("\n"));
}

/// A person cut `lines`, one and all below it, out of `p1` into `p2`.
struct Carry {
    files: Files,
    lines: Vec<Block>,
}

/// After `acts` with the shared page, each carried line stands once on its new
/// page with its id, its place and the value that no file shows. A person hears
/// no more than after the same acts in one document.
fn arrives(acts: impl Fn(Option<&'static str>) -> Carry, shared: &'static str, case: &str) {
    let Carry { mut files, lines } = acts(Some(shared));
    files.pass(REST);
    let seen = files.seen();
    let trace = files.trace.join("\n");
    for (name, view) in [("Holon", files.store_view()), ("files", files.files_view())] {
        for line in &lines {
            let on: Vec<&String> = (view.iter())
                .flat_map(|(page, lines)| lines.iter().map(move |line| (page, line)))
                .filter(|(_, seen)| seen.text.contains(&line.content))
                .map(|(page, _)| page)
                .collect();
            assert_eq!(
                on,
                ["p2"],
                "{case}: {name} has {} there: {seen:?}\n{trace}",
                line.content
            );
        }
    }
    assert!(
        files.store.mem.is_live(&lines[0].id),
        "{case}: another line arrived: {seen:?}\n{trace}"
    );
    let below = files.store.mem.subtree(&lines[0].id);
    let parts = |block: &Block| {
        (
            block.id.clone(),
            block.content.clone(),
            block.properties.get(hidden()).cloned(),
        )
    };
    let now: Vec<_> = below.iter().map(|stored| parts(&stored.block)).collect();
    let was: Vec<_> = lines.iter().map(parts).collect();
    assert_eq!(now, was, "{case}: another line arrived\n{trace}");
    if !seen.notices.is_empty() {
        let mut beside = acts(None).files;
        beside.pass(REST);
        let beside = beside.seen().notices;
        assert_eq!(
            seen.notices, beside,
            "{case}: one document has these at the right\n{trace}"
        );
    }
}

/// Each case runs, and the test names all red ones.
fn green_in_all(cases: impl IntoIterator<Item = (String, Box<dyn FnOnce(&str)>)>) {
    let mut red = Vec::new();
    let mut count = 0;
    for (case, run) in cases {
        count += 1;
        if let Err(panic) = check::silent(|| run(&case)) {
            let why = panic.downcast_ref::<String>().cloned();
            let at = check::PANIC_AT.take();
            red.push(format!(
                "REDCASE {case}: {at}: {}",
                why.unwrap_or_else(|| "a panic".into())
            ));
        }
    }
    println!("TWODOCS {count} cases, {} red", red.len());
    assert!(
        red.is_empty(),
        "{} of {count} red\n{}",
        red.len(),
        red.join("\n")
    );
}

/// `p1`, `p2` or no page is the shared one. Line `at` of `p1` goes to `p2`.
fn carry(
    org: bool,
    shared: Option<&'static str>,
    at: usize,
    (paste_first, between): (bool, usize),
    typed: Option<Typed>,
) -> Carry {
    let mut files = Files::new(org, &[0]);
    files
        .run(&Vec::from_iter(shared.map(Step::Share)))
        .expect("the start is green");
    let line = files.store.mem.subtree(&EntityUri::block("p1"))[at + 1]
        .block
        .id
        .clone();
    let lines = files
        .store
        .mem
        .subtree(&line)
        .iter()
        .map(|line| line.block.clone())
        .collect();
    files.step(Step::Carry(Carried {
        from: "a.outline",
        at,
        to: "b.outline",
        to_at: 0,
        what: CarryWhat::CutWithAllBelow,
        paste_first,
        between,
        typed,
    }));
    Carry { files, lines }
}

/// A line with one below it, and one alone. Both have a value that no file
/// shows.
const WITH_A_CHILD: usize = 0;
const ALONE: usize = 2;

const CALLS_OF_A_CARRY: usize = 40;

/// A line that a person cuts from a page and pastes into a page of another
/// document stands there once, also when Holon stops at any call.
/// Exhaustive over the order of the saves and the calls; a test for each
/// `shared` and `org`, for the time limit of one test.
fn arrives_at_each_stop(org: bool, shared: &'static str) {
    let mut cases = Cases::new();
    for (paste_first, between) in [(true, 0), (true, 40), (false, 0), (false, 40)] {
        for stop in std::iter::once(None).chain((0..CALLS_OF_A_CARRY).map(Some)) {
            let case = format!(
                "org {org}, shared {shared}, paste first {paste_first}, {between} between, stop {stop:?}"
            );
            cases.push((
                case,
                Box::new(move |case| {
                    let acts = |shared| {
                        let mut carry =
                            carry(org, shared, WITH_A_CHILD, (paste_first, between), None);
                        if let Some(calls) = stop {
                            carry.files.step(Step::Go(calls));
                            carry.files.step(Step::Crash(0));
                        }
                        carry
                    };
                    arrives(acts, shared, case);
                }),
            ));
        }
    }
    green_in_all(cases);
}

#[test]
fn files_a_line_carried_out_of_a_shared_page_arrives() {
    arrives_at_each_stop(false, "p1");
}

#[test]
fn files_a_line_carried_into_a_shared_page_arrives() {
    arrives_at_each_stop(false, "p2");
}

#[test]
fn files_a_line_carried_out_of_a_shared_org_page_arrives() {
    arrives_at_each_stop(true, "p1");
}

#[test]
fn files_a_line_carried_into_a_shared_org_page_arrives() {
    arrives_at_each_stop(true, "p2");
}

/// Assures that a paste in a file that cannot be read for a while arrives
/// later. When Holon saw the paste before, the old page keeps its line until
/// then.
#[test]
fn files_a_paste_in_another_document_waits_until_its_file_can_be_read() {
    let mut cases = Cases::new();
    for org in [false, true] {
        for shared in ["p1", "p2"] {
            for seen in [false, true] {
                let case = format!("org {org}, shared {shared}, Holon saw the paste {seen}");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let acts = |shared| {
                            let saves = (true, if seen { 40 } else { 0 });
                            let mut carry = carry(org, shared, WITH_A_CHILD, saves, None);
                            carry.files.step(Step::Readable("b.outline", false));
                            carry.files.pass(REST);
                            let trace = carry.files.trace.join("\n");
                            let stays = carry.files.store.mem.is_live(&carry.lines[0].id);
                            assert!(stays || !seen, "{case}: the line went\n{trace}");
                            carry.files.step(Step::Readable("b.outline", true));
                            carry
                        };
                        arrives(acts, shared, case);
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

/// A fault that a case beside an unread page still has.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Known {
    /// The text stands only in the file of the unread page, and no notice says
    /// so.
    Untold,
    /// A job starts again and again without news.
    Loops,
    /// The text ends in a kept copy with a notice, not on the new page.
    KeptCopy,
}

fn known(shared: &str, paste_first: bool, calls: usize) -> Option<Known> {
    match (shared, paste_first, calls) {
        ("p1", false, 4) => Some(Known::KeptCopy),
        ("p2", false, 0 | 4 | 8 | 12) | ("p2", true, 16 | 20) => Some(Known::Untold),
        ("p2", true, 8 | 12 | 24 | 28) => Some(Known::Loops),
        _ => None,
    }
}

/// A carry beside a shared page that cannot be read (its document is not
/// loaded, from the start or from the middle of the carry on) comes to rest,
/// exactly one notice names the line and the file of that page meanwhile while
/// Holon has it on its old page, and it arrives later.
fn beside_an_unread_page(fault: Option<Known>) {
    let mut cases = Cases::new();
    for shared in ["p1", "p2"] {
        for paste_first in [false, true] {
            for calls in (0..CALLS_OF_A_CARRY).step_by(4) {
                if known(shared, paste_first, calls) != fault {
                    continue;
                }
                let case =
                    format!("shared {shared}, paste first {paste_first}, away after {calls}");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let Carry { mut files, lines } =
                            carry(false, Some(shared), WITH_A_CHILD, (paste_first, 0), None);
                        files.step(Step::Go(calls));
                        let page = files.store.mem.subtree(&EntityUri::block(shared));
                        let ids = page.iter().map(|stored| stored.block.id.clone());
                        files.store.mem.not_loaded.extend(ids);
                        for line in &lines {
                            nothing_went(
                                &mut files,
                                &line.content,
                                "p2",
                                &format!("{case}, meanwhile"),
                            );
                        }
                        waits_with_one_notice(&files, &lines, shared, case);
                        files.store.mem.not_loaded.clear();
                        arrives_now(files, &lines, case);
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

#[test]
fn files_a_carry_beside_a_shared_page_that_cannot_be_read_waits_quietly_and_arrives() {
    beside_an_unread_page(None);
}

#[test]
#[ignore = "known red: Treat a shared page that is not loaded as waiting, not as ended"]
fn files_known_red_a_carry_into_an_unread_page_is_told_to_nobody() {
    beside_an_unread_page(Some(Known::Untold));
}

#[test]
#[ignore = "known red: Treat a shared page that is not loaded as waiting, not as ended"]
fn files_known_red_a_carry_into_an_unread_page_starts_jobs_again() {
    beside_an_unread_page(Some(Known::Loops));
}

#[test]
#[ignore = "known red: Treat a shared page that is not loaded as waiting, not as ended"]
fn files_known_red_a_carry_out_of_an_unread_page_ends_in_a_kept_copy() {
    beside_an_unread_page(Some(Known::KeptCopy));
}

/// Assures that the two pages do not wait for each other without an end, and
/// without a notice, when one of the files is out of reach around the cut.
#[test]
fn files_a_carry_to_another_document_ends_when_a_file_was_out_of_reach() {
    let (a, b) = ("a.outline", "b.outline");
    let ways: [(&str, Vec<Vec<Step>>); 5] = [
        (
            "a placeholder",
            vec![
                vec![Step::Placeholder(b, true)],
                vec![Step::Placeholder("", false)],
            ],
        ),
        ("a rename", vec![vec![Step::Rename(b, "d.outline")]]),
        (
            "the file of the cut too",
            vec![
                vec![Step::Readable(b, false)],
                vec![Step::Readable(a, false), Step::Readable(b, true)],
                vec![Step::Readable(a, true)],
            ],
        ),
        (
            "the file of the cut first",
            vec![
                vec![Step::Readable(a, false)],
                vec![Step::Readable(a, true)],
            ],
        ),
        (
            "a restart",
            vec![
                vec![Step::Readable(b, false)],
                vec![Step::Crash(0), Step::Readable(b, true)],
            ],
        ),
    ];
    let mut cases = Cases::new();
    for (name, way) in ways {
        for shared in ["p1", "p2"] {
            for saves in [(true, 0), (true, 40), (false, 0), (false, 40)] {
                let way = way.clone();
                let case = format!("{name}, shared {shared}, paste first {saves:?}");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let Carry { mut files, lines } =
                            carry(false, Some(shared), WITH_A_CHILD, saves, None);
                        for steps in way {
                            for step in steps {
                                files.step(step);
                            }
                            for line in &lines {
                                nothing_went(&mut files, &line.content, "p2", case);
                            }
                        }
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

/// Assures the same for a paste into a file that Holon does not know yet.
#[test]
fn files_a_line_carried_out_of_a_shared_page_into_a_new_file_is_not_lost() {
    let mut cases = Cases::new();
    for paste_first in [true, false] {
        for between in [0, 2, 5, 10, 40] {
            for known in [0, 5, 40] {
                let case = format!("paste first {paste_first}, {between} between, {known} before");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let mut files = Files::new(false, &[0]);
                        files.run(&[Step::Share("p1")]).expect("the start is green");
                        let stored = files.store.mem.subtree(&EntityUri::block("p1"));
                        let word = stored[WITH_A_CHILD + 1].block.content.clone();
                        files.step(Step::NewFile("c.outline", Some("n1")));
                        files.step(Step::Go(known));
                        files.step(Step::Carry(Carried {
                            from: "a.outline",
                            at: WITH_A_CHILD,
                            to: "c.outline",
                            to_at: 0,
                            what: CarryWhat::CutWithAllBelow,
                            paste_first,
                            between,
                            typed: None,
                        }));
                        nothing_went(&mut files, &word, "n1", case);
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

/// Assures that a word that Holon gets around the saves of a carry is not lost,
/// and that a person hears of it when it is not on the new page.
#[test]
fn files_a_word_typed_beside_a_carry_to_another_document_is_not_lost() {
    let mut cases = Cases::new();
    for shared in ["p1", "p2"] {
        for saves in [(true, 0), (true, 40), (false, 0), (false, 40)] {
            for calls in (0..CALLS_OF_A_CARRY).step_by(4) {
                for when in [
                    Typed::BeforeTheSaves,
                    Typed::BetweenTheSaves,
                    Typed::AfterTheSaves,
                ] {
                    let typed = when(calls);
                    let case = format!("shared {shared}, paste first {saves:?}, {typed:?}");
                    cases.push((
                        case,
                        Box::new(move |case| {
                            let Carry { mut files, lines } =
                                carry(false, Some(shared), ALONE, saves, Some(typed));
                            let word = format!("w{}", files.ledger.words());
                            nothing_went(&mut files, &lines[0].content, "p2", case);
                            nothing_went(&mut files, &word, "p2", case);
                        }),
                    ));
                }
            }
        }
    }
    green_in_all(cases);
}

/// Assures that a paste that the person takes back is an ordinary deletion, at
/// each call: the line comes back on neither page.
#[test]
fn files_a_paste_into_another_document_is_taken_back() {
    let mut cases = Cases::new();
    for org in [false, true] {
        for shared in ["p1", "p2"] {
            for calls in 0..CALLS_OF_A_CARRY {
                let case = format!("org {org}, shared {shared}, after {calls} calls");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let Carry { mut files, lines } =
                            carry(org, Some(shared), ALONE, (true, 0), None);
                        let (id, word) = (&lines[0].id, &lines[0].content);
                        files.step(Step::Go(calls));
                        let on = files.files_view()["p2"]
                            .iter()
                            .position(|line| line.text.contains(word));
                        files.step(Step::Edit(
                            "b.outline",
                            Op::Delete,
                            on.expect("the paste is there"),
                        ));
                        files.pass(REST);
                        let trace = files.trace.join("\n");
                        assert!(
                            !files.store.mem.is_live(id),
                            "{case}: {word} is back\n{trace}"
                        );
                        for view in [files.store_view(), files.files_view()] {
                            let shows =
                                view.values().flatten().any(|line| line.text.contains(word));
                            assert!(!shows, "{case}: {word} in {view:?}\n{trace}");
                        }
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

/// Assures that a paste does not wait for ever and unseen for a file with the
/// cut that nobody can read any more: it arrives, or a person hears of it.
#[test]
fn files_a_paste_whose_cut_file_goes_away_arrives_or_is_told() {
    let mut cases = Cases::new();
    let gone = || {
        let a = "a.outline";
        [
            Step::Readable(a, false),
            Step::Placeholder(a, true),
            Step::DeleteFile(a),
        ]
    };
    for org in [false, true] {
        for shared in ["p1", "p2"] {
            for saves in [(true, 0), (true, 40)] {
                for calls in (0..CALLS_OF_A_CARRY).step_by(8) {
                    for gone in gone() {
                        let case = format!(
                            "org {org}, shared {shared}, paste first {saves:?}, after {calls} {gone:?}"
                        );
                        cases.push((
                            case,
                            Box::new(move |case| {
                                let Carry { mut files, lines } =
                                    carry(org, Some(shared), WITH_A_CHILD, saves, None);
                                files.step(Step::Go(calls));
                                files.step(gone);
                                for line in &lines {
                                    nothing_went(&mut files, &line.content, "p2", case);
                                }
                            }),
                        ));
                    }
                }
            }
        }
    }
    green_in_all(cases);
}

/// Assures the same at each call that hangs, and again when its end comes.
#[test]
fn files_a_paste_into_another_document_beside_a_call_that_hangs_is_not_lost() {
    let mut cases = Cases::new();
    for shared in ["p1", "p2"] {
        for saves in [(true, 0), (true, 40), (false, 0), (false, 40)] {
            for calls in (0..CALLS_OF_A_CARRY).step_by(2) {
                let case = format!("shared {shared}, paste first {saves:?}, call {calls} hangs");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let Carry { mut files, lines } =
                            carry(false, Some(shared), WITH_A_CHILD, saves, None);
                        files.step(Step::Go(calls));
                        files.step(Step::Hang);
                        for end in ["it hangs", "it ended"] {
                            let case = format!("{case}, {end}");
                            for line in &lines {
                                nothing_went(&mut files, &line.content, "p2", &case);
                            }
                            files.step(Step::HangEnds(true));
                        }
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

/// Assures that the page of the cut still takes in its file when Holon deleted
/// the page of the paste, and that the word stands somewhere.
#[test]
fn files_a_line_carried_to_a_deleted_page_in_another_document_is_not_lost() {
    let mut cases = Cases::new();
    for org in [false, true] {
        for shared in ["p1", "p2"] {
            for paste_first in [false, true] {
                let case = format!("org {org}, shared {shared}, paste first {paste_first}");
                cases.push((
                    case,
                    Box::new(move |case| {
                        let Carry { mut files, lines } =
                            carry(org, Some(shared), ALONE, (paste_first, 0), None);
                        files.step(Step::DeletePage("p2"));
                        nothing_went(&mut files, &lines[0].content, "p2", case);
                        files.step(Step::Edit("a.outline", Op::Append, 1));
                        let typed = format!("w{}", files.ledger.words());
                        files.pass(REST);
                        let page = files.store_view();
                        let taken = page["p1"].iter().any(|line| line.text.contains(&typed));
                        assert!(
                            taken,
                            "{case}: {typed} waits: {page:?}\n{}",
                            files.trace.join("\n")
                        );
                    }),
                ));
            }
        }
    }
    green_in_all(cases);
}

/// Two devices made one page under one id. Until the store has one of them, an
/// edit of the file waits; then it arrives.
#[test]
fn files_an_edit_beside_a_page_that_two_devices_made_is_not_lost() {
    for org in [false, true] {
        for edit in [
            Step::Edit("a.outline", Op::Append, 1),
            Step::Holon("p1", Op::Append, 1),
        ] {
            let case = format!("org {org}, {edit:?}");
            let mut files = Files::new(org, &[0]);
            files.run(&[]).expect("the start is green");
            let page = EntityUri::block("p1");
            files.store.twice = Some(page.clone());
            files.step(edit);
            let word = format!("w{}", files.ledger.words());
            nothing_went(&mut files, &word, "p1", &case);
            files.store.twice = None;
            files.told.push(Told {
                doc: StoreDoc::Global,
                from_device: true,
                no: ChangeNo(files.store.change_no),
                pages: vec![page],
            });
            files.pass(REST);
            for view in [files.store_view(), files.files_view()] {
                assert!(
                    view["p1"].iter().any(|line| line.text.contains(&word)),
                    "{case}: {view:?}"
                );
            }
        }
    }
}

/// Assures that a saved record never names a change of the other document that
/// is not on the disk: `Call::SaveRecords` of the world looks at each save. All
/// orders of three steps; they are few, so none is drawn. One test for each
/// first step, so they run side by side.
fn a_saved_record_names_only_changes_on_the_disk(first: usize) {
    let steps = [
        Step::FromDevice,
        Step::Edit("a.outline", Op::Append, 1),
        Step::Edit("b.outline", Op::Append, 1),
        Step::Holon("p1", Op::Append, 1),
        Step::Holon("p2", Op::Append, 1),
        Step::Rest,
    ];
    let mut red = Vec::new();
    for shared in ["p1", "p2"] {
        for (second, third) in steps.iter().flat_map(|s| steps.iter().map(move |t| (s, t))) {
            let steps = [Step::Share(shared), steps[first], *second, *third];
            let end = check::silent(|| Files::new(false, &[0]).run(&steps));
            match end {
                Ok(Ok(_)) => {}
                Ok(Err(why)) => red.push(format!("{steps:?}: {why:?}")),
                Err(panic) => red.push(format!("{steps:?}: {:?}", panic.downcast_ref::<String>())),
            }
        }
    }
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}

#[test]
fn files_a_saved_record_names_only_changes_on_the_disk_after_a_change_from_a_device() {
    a_saved_record_names_only_changes_on_the_disk(0);
}

#[test]
fn files_a_saved_record_names_only_changes_on_the_disk_after_an_edit_of_the_first_file() {
    a_saved_record_names_only_changes_on_the_disk(1);
}

#[test]
fn files_a_saved_record_names_only_changes_on_the_disk_after_an_edit_of_the_second_file() {
    a_saved_record_names_only_changes_on_the_disk(2);
}

#[test]
fn files_a_saved_record_names_only_changes_on_the_disk_after_a_change_of_the_first_page_in_holon() {
    a_saved_record_names_only_changes_on_the_disk(3);
}

#[test]
fn files_a_saved_record_names_only_changes_on_the_disk_after_a_change_of_the_second_page_in_holon()
{
    a_saved_record_names_only_changes_on_the_disk(4);
}

#[test]
fn files_a_saved_record_names_only_changes_on_the_disk_after_a_rest() {
    a_saved_record_names_only_changes_on_the_disk(5);
}

/// The document of the first file cannot be saved when the second file comes
/// in. Assures that the record of the second file, whose version names both
/// documents, waits for both.
#[test]
fn files_a_saved_record_waits_for_the_save_of_both_documents() {
    let mut red = Vec::new();
    for org in [false, true] {
        for shared in ["p1", "p2"] {
            for fails in 1..=3 {
                let mut steps = vec![Step::Share(shared), Step::Edit("a.outline", Op::Append, 1)];
                steps.extend([Step::Fails(Kind::Save, Fault::Before)].repeat(fails));
                steps.push(Step::Edit("b.outline", Op::Append, 1));
                match check::silent(|| Files::new(org, &[0]).run(&steps)) {
                    Ok(Ok(_)) => {}
                    Ok(Err(why)) => red.push(format!("{org} {steps:?}: {why:?}")),
                    Err(panic) => red.push(format!(
                        "{org} {steps:?}: {:?}",
                        panic.downcast_ref::<String>()
                    )),
                }
            }
        }
    }
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}
