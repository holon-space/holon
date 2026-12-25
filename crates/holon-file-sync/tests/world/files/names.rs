//! The fixed cases of names that a disk or a title rule compares in its own
//! way, and of long pages.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

/// COUNT: one file got another spelling of its own name.
pub const RESPELLED: &str = "a file gets another spelling of its name on a disk that has one";
const A: &str = "a.outline";
const B: &str = "b.outline";
const UPPER: &str = "A.outline";
/// One letter, and a letter with a mark behind it.
const ONE: &str = "\u{dc}ber.outline";
const TWO: &str = "U\u{308}ber.outline";
const ONE_TITLE: &str = "\u{dc}ber";
const TWO_TITLE: &str = "U\u{308}ber";
pub const FILES: [&str; 5] = [UPPER, "B.outline", ONE, TWO, "\u{fc}ber.outline"];
pub const DOT: &str = ".a";
/// 260 bytes, in 130 letters.
pub const TOO_LONG: &str = "\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}\u{fc}";

/// No file has the name of this title: a listing does not show it, or no disk
/// takes it.
pub fn gives_no_name(title: &str) -> bool {
    title.starts_with('.') || takes_no_disk(title)
}

pub fn takes_no_disk(title: &str) -> bool {
    crate::world::disk::is_too_long(&format!("{}.outline", ledger::file_name(title)))
}

/// Two names in another letter case or Unicode form (NAMESPELLING1987).
pub fn other_spelling(one: &str, other: &str) -> bool {
    one != other && holon_api::caseless_fold(one) == holon_api::caseless_fold(other)
}

fn run(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) -> Stats {
    let mut stats = Stats::default();
    for steps in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: (ORDERS.iter().take(orders))
                    .map(|order| order.to_vec())
                    .collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    let idle: Vec<_> = (stats.done.keys())
        .filter(|k| k.ends_with("nothing"))
        .collect();
    assert!(idle.is_empty(), "{idle:?}");
    stats
}

/// The steps on a disk that keeps all spellings apart, and on one that does
/// not.
fn on_both(cases: impl IntoIterator<Item = Vec<Step>>) -> Stats {
    let both = |steps: Vec<Step>| [steps.clone(), [vec![Folds], steps].concat()];
    run(cases.into_iter().flat_map(both), ORDERS.len())
}

/// A person gives a file another spelling of its own name, alone, with a
/// change on each side, and there and back.
#[test]
fn files_a_file_gets_another_spelling_of_its_name() {
    let mut cases = Vec::new();
    for (first, from, to) in [
        (vec![], A, UPPER),
        (vec![Rename(A, ONE), Rest], ONE, TWO),
        (vec![Rename(A, TWO), Rest], TWO, ONE),
    ] {
        let page = "p1";
        for then in [
            vec![],
            vec![Rest, Edit(to, Op::Append, 0)],
            vec![Edit(to, Op::Append, 0)],
            vec![Holon(page, Op::Append, 1)],
            vec![Rest, Holon(page, Op::Append, 1)],
            vec![Rest, Rename(to, from)],
            vec![Rest, Crash(0)],
            vec![Rest, DeleteFile(to)],
        ] {
            cases.push([first.clone(), vec![Rename(from, to)], then].concat());
        }
    }
    let stats = on_both(cases);
    assert!(stats.done.contains_key(RESPELLED));
}

/// A title that differs from the name of the file in its spelling alone gives
/// the file no new name.
#[test]
fn files_a_title_gets_another_spelling() {
    on_both([
        vec![Name("p1", "A"), Rest, Called("p1", "a")],
        vec![Name("p1", "A"), Edit(A, Op::Append, 0)],
        vec![
            Name("p1", ONE_TITLE),
            Rest,
            Name("p1", TWO_TITLE),
            Rest,
            Edit(ONE, Op::Append, 0),
        ],
        vec![
            Name("p1", TWO_TITLE),
            Rest,
            Name("p1", ONE_TITLE),
            Rest,
            Edit(TWO, Op::Append, 0),
        ],
    ]);
}

/// The title of one page is another spelling of the name of the other file.
/// The other file goes later, and its name is free.
#[test]
fn files_a_title_is_a_spelling_of_another_file() {
    on_both([
        vec![Name("p2", "A")],
        vec![Name("p2", "A"), Rest, DeleteFile(A), Rest, Called("p2", "A")],
        vec![
            Name("p2", "A"),
            Rest,
            Rename(A, "c.outline"),
            Rest,
            Called("p2", "A"),
        ],
    ]);
    let two = vec![Name("p1", ONE_TITLE), Name("p2", TWO_TITLE), Rest];
    run(
        [
            [vec![Folds], two.clone(), vec![Edit(B, Op::Append, 0)]].concat(),
            [two, vec![Edit(TWO, Op::Append, 0)]].concat(),
        ],
        ORDERS.len(),
    );
}

/// No disk takes the name, or no listing shows it.
#[test]
fn files_a_title_that_makes_a_name_no_disk_takes_or_shows() {
    let mut cases = Vec::new();
    for title in [TOO_LONG, DOT] {
        cases.extend([
            vec![Name("p1", title)],
            vec![Name("p1", title), Rest, Holon("p1", Op::Append, 0)],
            vec![Name("p1", title), Rest, Edit(A, Op::Append, 0)],
            vec![Name("p1", title), Rest, Name("p1", "d")],
            vec![Name("p1", title), Rest, Crash(0)],
        ]);
    }
    run(cases, ORDERS.len());
}

/// A person gives the page another title in the text of its file, while the
/// disk refuses the name of the old one.
#[test]
fn files_a_title_in_the_text_ends_the_wait_for_a_refused_name() {
    let mut stats = Stats::default();
    // The text of an org file holds no title.
    stats.case(&Case {
        org: false,
        merges: true,
        orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
        steps: vec![
            Name("p1", TOO_LONG),
            Rest,
            FileTitle(A, "d"),
            Rest,
            Called("p1", "d"),
        ],
    });
    stats.report();
}

/// Both sides change lines at the end and in the middle of a long page.
#[test]
fn files_a_long_page() {
    let begin = std::time::Instant::now();
    let mut cases = Vec::new();
    for count in [100, 300] {
        let grown = vec![AddMany(A, count), Rest];
        for then in [
            vec![
                Edit(A, Op::Append, count),
                Holon("p1", Op::Append, count / 2),
            ],
            vec![Edit(A, Op::Delete, count / 2), Holon("p1", Op::Add, count)],
            vec![AddMany(A, 100), Holon("p1", Op::Replace, count)],
        ] {
            cases.push([grown.clone(), then].concat());
        }
    }
    run(cases, 1);
    println!(
        "COUNT long pages took {:.1} s",
        begin.elapsed().as_secs_f64()
    );
}

/// A new page whose name is another spelling of a file that is there: the
/// other file stays as it is. It gets its own file when that one goes.
#[test]
fn files_a_new_page_has_a_spelling_of_another_file() {
    on_both([
        vec![NewPage("A")],
        vec![NewPage("A"), Rest, Edit(A, Op::Append, 0)],
        vec![NewPage("A"), Rest, DeleteFile(A)],
        vec![NewPage(ONE_TITLE), Rest, NewPage(TWO_TITLE)],
    ]);
}

/// A file without an id gets another spelling of its name before Holon read
/// it, in the middle of the first take-in, and after it: one page has it.
#[test]
fn files_a_file_without_an_id_gets_another_spelling() {
    let new = || NewFile("c.outline", None);
    let other = || Rename("c.outline", "C.outline");
    let edit = || Edit("C.outline", Op::Append, 0);
    on_both([
        vec![new(), other()],
        vec![new(), Go(2), other()],
        vec![new(), Go(5), other(), Rest, edit()],
        vec![new(), Rest, other(), edit()],
        vec![new(), Rest, other(), Rest, edit()],
    ]);
}

/// The page above a new page has a name that no folder can have: the new page
/// has no file until the page above gets another name.
#[test]
fn files_a_new_page_below_a_name_no_disk_takes_or_shows() {
    let mut cases = Vec::new();
    for title in [TOO_LONG, DOT] {
        for before in [vec![], vec![Rest], vec![Go(4)]] {
            let named = [vec![Name("p1", title)], before].concat();
            let below = [named, vec![NewPageBelow("p1", "b", 0), Rest]].concat();
            cases.push(below.clone());
            cases.push([below.clone(), vec![Crash(0)]].concat());
            cases.push([below, vec![Name("p1", "d"), Rest]].concat());
        }
    }
    let stats = run(cases, ORDERS.len());
    assert!(stats.excused.contains_key(judge::BELOW_NO_NAME));
}

/// No file can be made for a new page of this title.
#[test]
fn files_a_new_page_with_a_name_no_disk_takes_or_shows() {
    run(
        [TOO_LONG, DOT].map(|title| vec![NewPage(title), Rest, Crash(0)]),
        ORDERS.len(),
    );
}

/// A line becomes a page below one whose title no disk takes as a folder: the
/// line stays in the old file, and one notice tells the path.
#[test]
fn files_a_page_below_one_with_a_name_no_disk_takes() {
    let below = |at| vec![Name("p1", TOO_LONG), Rest, ToPage("p1", at), Rest, Wait(20)];
    let stats = run([below(0), below(2)], ORDERS.len());
    assert!(stats.times_excused(judge::BELOW_A_LONG_NAME) > 0, "{:?}", stats.excused);
}

/// No disk takes the names of two pages, and the file of one of them stays at
/// the path of a third page: Holon tries the three less and less.
#[test]
fn files_pages_that_can_get_no_file_are_tried_less_and_less() {
    let waits = vec![Name("p2", TOO_LONG), NewPageBelow("p2", "c", 0), NewPage("b"), Rest];
    let stats = run([waits], ORDERS.len());
    assert!(stats.times_excused(judge::BELOW_A_LONG_NAME) > 0, "{:?}", stats.excused);
}
