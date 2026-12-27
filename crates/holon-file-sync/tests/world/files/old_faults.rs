//! OLDFAULTS1987: faults of the file sync before this crate, each with its
//! number. The nine rules judge each case, and `end` says what the person has
//! at the end, for the ends that no rule judges.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::judge::Seen;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";

/// The first word that a case types: the lines of the start have six.
const NEW: &str = "w7";

struct Old {
    name: &'static str,
    steps: Vec<Step>,
    end: fn(&Seen) -> bool,
}

fn old(name: &'static str, steps: Vec<Step>, end: fn(&Seen) -> bool) -> Old {
    Old { name, steps, end }
}

fn is(line: &ledger::Line, id: &str) -> bool {
    line.id.as_deref() == Some(id)
}

/// The pages of the store with this line, and its depth in each.
fn places(seen: &Seen, id: &str) -> Vec<(String, usize)> {
    let of = |(page, lines): (&String, &Vec<ledger::Line>)| {
        let here = lines.iter().filter(|l| is(l, id));
        Vec::from_iter(here.map(|l| (page.clone(), l.depth)))
    };
    seen.store.iter().flat_map(of).collect()
}

fn only_on(seen: &Seen, id: &str, page: &str) -> bool {
    matches!(&places(seen, id)[..], [(at, _)] if at == page)
}

fn depth_of_text(seen: &Seen, word: &str) -> Vec<usize> {
    let lines = seen.store.values().flatten();
    let has = lines.filter(|l| l.text.split(' ').any(|w| w == word));
    has.map(|l| l.depth).collect()
}

fn new_word_stands(seen: &Seen) -> bool {
    depth_of_text(seen, NEW).len() == 1
}

/// The lost line comes back above the new one with a notice
/// (BELOWLOSTLINE1987), or Holon had taken the deletion in, and its first line
/// was l3.
fn new_line_below_the_lost_or_the_next_one(seen: &Seen) -> bool {
    let above = |id: &str| {
        let lines = &seen.store["p1"];
        let at = lines.iter().position(|l| l.text == NEW);
        at.is_some_and(|at| at > 0 && lines[at].depth == 1 && is(&lines[at - 1], id))
    };
    let back = |n: &Notice| {
        matches!(&n.about, About::Line(l) if l.id() == "l1") && n.what == What::PutBack
    };
    above("l1") && seen.notices.iter().any(back) || above("l3") && places(seen, "l1").is_empty()
}

fn new_word_beside_the_moved_line(seen: &Seen) -> bool {
    only_on(seen, "l1", "p2") && new_word_stands(seen)
}

fn all_lines_and_the_new_word(seen: &Seen) -> bool {
    ["l1", "l2", "l3"].iter().all(|id| only_on(seen, id, "p1")) && new_word_stands(seen)
}

/// The cut stands only in the slot of a write of Holon: the line stays, and the
/// paste is a line of its own (CUTINSLOT1987).
fn moved_or_stays_with_a_notice(seen: &Seen) -> bool {
    let stays = |n: &Notice| matches!(&n.what, What::LinesStay(ids) if ids.iter().any(|id| id.id() == "l1"));
    new_word_beside_the_moved_line(seen)
        || only_on(seen, "l1", "p1") && new_word_stands(seen) && seen.notices.iter().any(stays)
}

fn first_line_moved(seen: &Seen) -> bool {
    only_on(seen, "l1", "p2")
}

fn third_line_is_a_child(seen: &Seen) -> bool {
    places(seen, "l3") == [("p1".to_string(), 1)]
}

fn third_line_is_first(seen: &Seen) -> bool {
    seen.store.get("p1").is_some_and(|l| is(&l[0], "l3"))
}

fn child_stands_beside(seen: &Seen) -> bool {
    let beside = [("p2".to_string(), 0)];
    places(seen, "l1") == beside && places(seen, "l2") == beside
}

/// Of the two children, the last one stands beside the line.
fn one_child_stands_beside(seen: &Seen) -> bool {
    let mut depths = depth_of_text(seen, NEW);
    depths.extend(places(seen, "l2").iter().map(|(_, depth)| *depth));
    depths.sort();
    first_line_moved(seen) && depths == [0, 1]
}

/// The deleted line is back with l3 below it, or it is gone and l3 stands.
fn third_line_stands(seen: &Seen) -> bool {
    match &places(seen, "l3")[..] {
        [(at, 0)] => at == "p1" && places(seen, "l1").is_empty(),
        [(at, 1)] => at == "p1" && only_on(seen, "l1", "p1"),
        _ => false,
    }
}

fn new_word_below_the_first_line(seen: &Seen) -> bool {
    let lines = Vec::from_iter(seen.store.values().flatten());
    let first = lines.iter().position(|l| is(l, "l1")).expect("l1 stands");
    let below = lines[first + 1..]
        .iter()
        .take_while(|l| l.depth > lines[first].depth);
    new_word_stands(seen) && below.filter(|l| l.text == NEW).count() == 1
}

/// A stop can take back what no save of the store had (LOSTMOVE1987): first the
/// move, then the new line.
fn new_word_below_the_first_line_or_not_saved(seen: &Seen) -> bool {
    let not_saved = only_on(seen, "l1", "p1") && depth_of_text(seen, NEW).is_empty();
    let once = ["p1", "p2"].iter().any(|page| only_on(seen, "l1", page));
    once && new_word_below_the_first_line(seen) || not_saved
}

fn carry(what: CarryWhat, paste_first: bool, between: usize) -> Step {
    Carry(Carried {
        from: A,
        at: 0,
        to: B,
        to_at: 2,
        what,
        paste_first,
        between,
        typed: None,
    })
}

const TO_P2: Step = Move {
    page: "p1",
    at: 0,
    to: "p2",
    to_at: 2,
};
const BELOW_THE_FIRST: Step = Move {
    page: "p1",
    at: 2,
    to: "p1",
    to_at: 1,
};
const TO_THE_TOP: Step = ShiftHolon(
    "p1",
    Shift {
        at: 2,
        count: 1,
        to: 0,
    },
);
const ADDED_BELOW: Step = Holon("p1", Op::AddBelow, 0);

/// Each change of Holon in p1, and what it left when nothing undoes it.
#[expect(clippy::type_complexity, reason = "the columns of one table")]
const CHANGES: [(Step, fn(&Seen) -> bool); 5] = [
    (TO_P2, first_line_moved),
    (BELOW_THE_FIRST, third_line_is_a_child),
    (TO_THE_TOP, third_line_is_first),
    (ADDED_BELOW, all_lines_and_the_new_word),
    (Holon("p1", Op::Append, 0), all_lines_and_the_new_word),
];

fn copied_and_then_changed() -> Vec<Old> {
    let copy = carry(CarryWhat::Copy, false, 0);
    let mut cases = Vec::new();
    for go in [0, 2, 5, 9, 14, 20] {
        for later in [0, 4, 20] {
            cases.push(old(
                "2145 the copied line gets a word in Holon and moves to the page of the copy",
                vec![copy, Go(go), Holon("p1", Op::Append, 0), Go(later), TO_P2],
                new_word_beside_the_moved_line,
            ));
        }
        cases.push(old(
            "2145 Holon adds a line below the original, and the person cuts the original",
            vec![copy, Go(go), ADDED_BELOW, Edit(A, Op::Delete, 0)],
            new_word_beside_the_moved_line,
        ));
        cases.push(old(
            "2145 an old copy is pasted, and its original goes without the line that Holon added",
            vec![ADDED_BELOW, Go(go), carry(CarryWhat::CutAlone, true, 6)],
            moved_or_stays_with_a_notice,
        ));
        cases.push(old(
            "2145 a pasted line is changed before its original goes",
            vec![copy, Edit(B, Op::Append, 3), Go(go), Edit(A, Op::Delete, 0)],
            |seen| new_word_beside_the_moved_line(seen) && seen.notices.is_empty(),
        ));
        cases.push(old(
            "46 Holon adds a line below a copied line, and moves the copied line",
            vec![copy, Go(go), ADDED_BELOW, TO_P2],
            |seen| only_on(seen, "l1", "p2") && new_word_below_the_first_line(seen),
        ));
        cases.push(old(
            "50 the same, and Holon stops",
            vec![copy, Go(go), ADDED_BELOW, TO_P2, Crash(0)],
            new_word_below_the_first_line_or_not_saved,
        ));
    }
    cases
}

fn pasted_beside() -> Vec<Old> {
    let mut cases = Vec::new();
    for paste_first in [false, true] {
        for between in [0, 1, 3, 6, 9, 12, 20, 40] {
            let beside = carry(CarryWhat::CutLastChildBeside, paste_first, between);
            cases.push(old(
                "2200 a child is pasted beside its parent in another file",
                vec![beside],
                child_stands_beside,
            ));
            cases.push(old(
                "2200 the same after a rest, with a stop behind it",
                vec![Rest, beside, Rest, Crash(0)],
                child_stands_beside,
            ));
            cases.push(old(
                "2199 one of two children, one of them new in Holon, is pasted beside its parent",
                vec![ADDED_BELOW, Rest, beside],
                one_child_stands_beside,
            ));
        }
    }
    cases
}

fn new_name() -> Vec<Old> {
    let mut cases = Vec::new();
    for (change, end) in CHANGES {
        for go in [0, 1, 2, 3, 5, 7, 9, 11, 13, 16, 20] {
            cases.push(old(
                "2243 1947 a change in Holon, then the file gets a new name",
                vec![change, Go(go), Rename(A, C)],
                end,
            ));
            cases.push(old(
                "2243 1947 the file gets a new name, then a change in Holon",
                vec![Rename(A, C), Go(go), change],
                end,
            ));
        }
        for go in [0, 4, 9, 14] {
            cases.push(old(
                "2243 the title changes in Holon, and Holon changes the page further",
                vec![Name("p1", "c"), Go(go), change],
                end,
            ));
            cases.push(old(
                "1117 the watcher loses the new name",
                vec![change, Go(go), Rename(A, C), Lose],
                end,
            ));
            cases.push(old(
                "1948 the file is copied, the old one goes, and Holon changes the page",
                vec![CopyFile(A, C), Rest, DeleteFile(A), Go(go), change],
                end,
            ));
        }
    }
    cases
}

fn back_again() -> Vec<Old> {
    let all_lines: fn(&Seen) -> bool =
        |seen| ["l1", "l2", "l3"].iter().all(|id| only_on(seen, id, "p1"));
    let mut cases = Vec::new();
    for between in [Go(0), Go(6), Go(14), Rest, Crash(0)] {
        cases.push(old(
            "2118 a page file goes and comes back",
            vec![DeleteFile(A), between, BringBack],
            all_lines,
        ));
    }
    cases
}

fn read_beside_a_change() -> Vec<Old> {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for (change, end) in &CHANGES[..3] {
            cases.push(old(
                "2257 a line moves in Holon while a save of its file is read",
                vec![Edit(A, Op::Append, 0), Go(go), *change],
                *end,
            ));
        }
        cases.push(old(
            "2270 Holon adds a line below one that the file just lost",
            vec![Edit(A, Op::Delete, 0), Go(go), ADDED_BELOW],
            new_line_below_the_lost_or_the_next_one,
        ));
        cases.push(old(
            "90 Holon moves a line below one that the file just lost",
            vec![Edit(A, Op::Delete, 0), Go(go), BELOW_THE_FIRST],
            third_line_stands,
        ));
        cases.push(old(
            "819 a late change of a page whose file went",
            vec![DeleteFile(A), Go(go), Holon("p1", Op::Append, 0)],
            |_| true,
        ));
        cases.push(old(
            "819 a change of a page and then its file goes",
            vec![Holon("p1", Op::Append, 0), Go(go), DeleteFile(A)],
            |_| true,
        ));
    }
    cases
}

fn beside_a_file_that_nobody_can_read() -> Vec<Old> {
    let cut = carry(CarryWhat::CutWithAllBelow, false, 0);
    vec![
        old(
            "1185 a line moves while Holon is off, and a third file is unreadable",
            vec![NewFile(C, None), Rest, cut, Readable(C, false), Crash(0)],
            first_line_moved,
        ),
        old(
            "1185 a line moves while Holon is off into a file that is unreadable at the start",
            vec![Rest, cut, Readable(B, false), Crash(0)],
            // Only its last record says what stands in b (REFUSEDNAMES1987).
            |seen| {
                let told = |n: &Notice| {
                    matches!(&n.what, What::CannotRead(_))
                        && matches!(&n.about, About::File(f) if f.as_str() == B)
                };
                places(seen, "l1").is_empty() && seen.notices.iter().any(told)
            },
        ),
        old(
            "1185 the same, and the file can be read again",
            vec![
                Rest,
                cut,
                Readable(B, false),
                Crash(0),
                Rest,
                Readable(B, true),
            ],
            first_line_moved,
        ),
    ]
}

/// Each case in both formats and in each order of the looks.
fn holds(cases: Vec<Old>) {
    let mut stats = Stats::default();
    for Old { name, steps, end } in cases {
        for org in [false, true] {
            let case = Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            };
            for order in &case.orders {
                let red = match stats.run(&case, order) {
                    Ok(seen) if end(&seen) => continue,
                    Ok(seen) => Red {
                        class: format!("END {name}"),
                        why: format!("{:?}\n  {:?}", seen.store, seen.notices),
                        trace: stats.last_trace.clone(),
                    },
                    Err(red) => red,
                };
                println!("REDCASE {}: {name}: {case:?} {order:?}", red.class);
                stats.red(1, case.clone(), red);
            }
        }
    }
    // A late change can find its page gone, but not each time.
    let never = |idle: &&str| !stats.done.contains_key(*idle);
    let idle = (stats.done.keys()).filter_map(|did| did.strip_suffix(" did nothing"));
    assert_eq!(idle.filter(never).collect::<Vec<_>>(), Vec::<&str>::new());
    stats.report();
}

#[test]
fn files_old_faults_a_copied_line_changes_in_holon() {
    holds(copied_and_then_changed());
}

#[test]
fn files_old_faults_a_child_is_pasted_beside_its_parent() {
    holds(pasted_beside());
}

#[test]
fn files_old_faults_a_page_file_gets_a_new_name() {
    holds(new_name());
}

#[test]
fn files_old_faults_a_page_file_comes_back() {
    holds(back_again());
}

#[test]
fn files_old_faults_a_file_is_read_beside_a_change() {
    holds(read_beside_a_change());
}

#[test]
fn files_old_faults_another_file_cannot_be_read() {
    holds(beside_a_file_that_nobody_can_read());
}
