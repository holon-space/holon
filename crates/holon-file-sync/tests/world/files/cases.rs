//! The fixed cases, each in both formats and in several orders of the looks.

use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;

use super::super::cut_words;
use super::super::records::MOST_LOST;
use super::Step::*;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::*;

pub(super) const ORDERS: [&[usize]; 6] = [
    &[0],
    &[LAST],
    &[0, LAST],
    &[1, 0, 2],
    &[LAST, 1, 1, 0],
    &[2, 5, 1, 7, 3],
];

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const D: &str = "d.outline";

/// Each case in both formats and in all orders.
fn all(cases: impl IntoIterator<Item = Vec<Step>>) {
    in_orders(cases, ORDERS.len());
}

/// The next case takes the next orders.
pub(super) fn in_orders(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) -> Stats {
    let stats = stats_of(cases, orders);
    stats.report();
    stats
}

fn stats_of(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) -> Stats {
    let mut stats = Stats::default();
    for (n, steps) in cases.into_iter().enumerate() {
        for org in [false, true] {
            let orders = ORDERS.iter().cycle().skip(n).take(orders);
            stats.case(&Case {
                org,
                merges: true,
                orders: orders.map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats
}

const fn carry(from: &'static str, at: usize, to: &'static str, what: CarryWhat) -> Carried {
    Carried {
        from,
        at,
        to,
        to_at: 2,
        what,
        paste_first: false,
        between: 0,
        typed: None,
    }
}

const CUTS: [CarryWhat; 2] = [CarryWhat::CutAlone, CarryWhat::CutWithAllBelow];

#[test]
fn files_edits_in_two_files_and_in_holon() {
    all([vec![
        Edit(A, Op::Append, 0),
        Edit(B, Op::Add, 2),
        Holon("p1", Op::Add, 2),
        Holon("p2", Op::Replace, 0),
        Rest,
        Edit(A, Op::Delete, 0),
        Holon("p2", Op::Delete, 0),
    ]]);
}

#[test]
fn files_a_line_is_cut_and_pasted_into_another_file() {
    let mut cases = Vec::new();
    for what in CUTS {
        for paste_first in [false, true] {
            for between in [0, 1, 6] {
                cases.push(vec![Carry(Carried {
                    paste_first,
                    between,
                    ..carry(A, 0, B, what)
                })]);
            }
        }
    }
    all(cases);
}

/// The second save comes at each point of the first take-in and of its save,
/// and each of the next picks is the first or the last thing that waits. Holon
/// deletes nothing, so no notice may say it.
#[test]
fn files_a_cut_and_its_paste_meet_in_each_order() {
    let mut stats = Stats::default();
    for picks in 0..8 {
        let order = [1, 2, 4].map(|bit| if picks & bit == 0 { 0 } else { LAST });
        for paste_first in [false, true] {
            for between in 0..=12 {
                stats.case(&Case {
                    merges: true,
                    org: false,
                    orders: vec![order.to_vec()],
                    steps: vec![Carry(Carried {
                        paste_first,
                        between,
                        ..carry(A, 0, B, CarryWhat::CutWithAllBelow)
                    })],
                });
            }
        }
    }
    // Without the join of the moves, a line that lives on another page has no
    // end.
    stats
        .reds
        .retain(|class, _| !class.starts_with(super::check::WAITS));
    assert!(stats.green > 0);
    stats.report();
}

/// The line stands in the other file before the first file goes without it.
/// `go` ends the wait at each point of the write.
#[test]
fn files_holon_deletes_a_line_that_a_person_pastes() {
    let mut cases = Vec::new();
    for what in [
        CarryWhat::Copy,
        CarryWhat::CutAlone,
        CarryWhat::CutWithAllBelow,
    ] {
        for go in 0..=16 {
            cases.push(vec![
                Holon("p1", Op::Delete, 0),
                Go(go),
                Carry(carry(A, 0, B, what)),
            ]);
        }
    }
    let mut stats = Stats::default();
    for steps in cases {
        stats.case(&Case {
            merges: true,
            org: false,
            orders: ORDERS.map(<[usize]>::to_vec).to_vec(),
            steps,
        });
    }
    // Without the join of the moves, a line that lives on another page has no
    // end.
    stats
        .reds
        .retain(|class, _| !class.starts_with(super::check::WAITS));
    assert!(stats.green > 0);
    stats.report();
}

/// The person cuts a line and pastes it at another place of its file, or saves
/// both at once, while Holon deletes it, the line above it or the one below it.
#[test]
fn files_holon_deletes_a_line_that_a_person_moves_in_its_file() {
    let mut stats = Stats::default();
    let ways = [
        (CarryWhat::CutAlone, false),
        (CarryWhat::CutWithAllBelow, false),
        (CarryWhat::CutWithAllBelow, true),
    ];
    for (what, paste_first) in ways {
        for n in 0..81 {
            let [deleted, at, to_at] = [n % 3, n / 3 % 3, n / 9 % 3];
            let go = [0, 3, 8][n / 27];
            let carried = Carried {
                to_at,
                paste_first,
                ..carry(A, at, A, what)
            };
            stats.case(&Case {
                merges: true,
                org: false,
                orders: ORDERS.map(<[usize]>::to_vec).to_vec(),
                steps: vec![Holon("p1", Op::Delete, deleted), Go(go), Carry(carried)],
            });
        }
    }
    // The store has the new line, and Holon did not write its id yet.
    for go in 0..28 {
        for to_at in [0, 1] {
            let moved = Carry(Carried {
                to_at,
                ..carry(A, 3, A, CarryWhat::CutAlone)
            });
            let add = Edit(A, Op::Add, 2);
            stats.case(&Case {
                merges: true,
                org: false,
                orders: ORDERS.map(<[usize]>::to_vec).to_vec(),
                steps: vec![add, Go(go), Holon("p1", Op::Delete, 3), moved],
            });
        }
    }
    assert!(stats.green > 0);
    stats.report();
    assert!(
        stats.done.contains_key(super::NO_ID_DELETED_AND_MOVED),
        "{:?}",
        stats.done
    );
}

/// Holon deleted the line before the file went, between the end of its record
/// and the end of its page, or after both. An order in which the page went
/// makes it again with all lines; in another one the deletion stays. So each
/// order has its own end, and the ends of two orders are not compared.
#[test]
fn files_a_line_that_holon_deleted_comes_back_with_its_old_file() {
    let mut cases = Vec::new();
    for go in 0..=20 {
        cases.push(vec![
            Holon("p1", Op::Delete, 0),
            DeleteFile(A),
            Go(go),
            BringBack,
        ]);
        cases.push(vec![
            DeleteFile(A),
            Go(go),
            Holon("p1", Op::Delete, 0),
            Go(18),
            BringBack,
        ]);
    }
    let mut stats = Stats::default();
    let mut ends = [0; 2];
    for steps in cases {
        for org in [false, true] {
            for order in ORDERS {
                let case = Case {
                    merges: true,
                    org,
                    orders: vec![order.to_vec()],
                    steps: steps.clone(),
                };
                let seen = stats.run(&case, order).unwrap_or_else(|red| {
                    panic!("{case:?}: {}\n    {}", red.why, red.trace.join("\n    "))
                });
                let lines = seen.store["p1"].iter().filter_map(|l| l.id.as_deref());
                let lines = Vec::from_iter(lines);
                let all = lines == ["l1", "l2", "l3"];
                assert!(all || lines == ["l3"], "{case:?}: {lines:?}");
                assert_eq!(all, seen.let_go.contains("p1"), "{case:?}: {lines:?}");
                assert!(
                    all || seen.notices.is_empty(),
                    "{case:?}: {:?}",
                    seen.notices
                );
                ends[usize::from(all)] += 1;
            }
        }
    }
    println!("the deletion stays, all lines are back: {ends:?}");
    assert!(ends.iter().all(|times| *times > 0), "{ends:?}");
    stats.report();
}

/// The original goes with its page in Holon, and its copy stands in a file that
/// nobody can read until the page of this one is deleted too.
#[test]
fn files_a_copy_of_a_file_whose_page_goes_two_times_has_its_hidden_values() {
    let mut cases = Vec::new();
    for between in [0, 3] {
        for go in [0, 7, 13, 25] {
            for last in [0, 1, 25] {
                let copy = Carried {
                    to_at: 3,
                    paste_first: true,
                    between,
                    ..carry(A, 2, B, CarryWhat::Copy)
                };
                cases.push(vec![
                    Carry(copy),
                    DeletePage("p1"),
                    Go(go),
                    Readable(B, false),
                    Rest,
                    DeletePage("p2"),
                    Go(last),
                    Readable(B, true),
                ]);
            }
        }
    }
    let mut stats = Stats::default();
    let mut ends = [0; 2];
    for (n, steps) in cases.into_iter().enumerate() {
        for org in [false, true] {
            for order in ORDERS.iter().cycle().skip(n).take(3) {
                let case = |steps: &[Step]| Case {
                    merges: true,
                    org,
                    orders: vec![order.to_vec()],
                    steps: steps.to_vec(),
                };
                let before = stats.run(&case(&steps[..4]), order);
                let end = before.and_then(|b| Ok((b, stats.run(&case(&steps), order)?)));
                let (before, seen) = match end {
                    Ok(both) => both,
                    Err(red) => {
                        stats.red(1, case(&steps), red);
                        continue;
                    }
                };
                // The page comes back only for a text that Holon did not read
                // before the user deleted it (LATEOFDELETED1987).
                let read = before.store["p2"].iter().any(|l| l.text == "w3");
                let lines = seen.store.get("p2").into_iter().flatten();
                let words = Vec::from_iter(lines.map(|l| &*l.text));
                let told = ["p2", "l3"].map(|id| super::judge::life_told(id, id, &seen));
                let right = if read {
                    seen.store.is_empty() && !told[0]
                } else {
                    words == ["w4", "w5", "w3", "w6"] && told == [true; 2]
                };
                if !right {
                    let red = Red {
                        class: "THE END OF THE SECOND PAGE".into(),
                        why: format!("read before: {read}, {:?}, {:?}", seen.store, seen.notices),
                        trace: Vec::new(),
                    };
                    stats.red(1, case(&steps), red);
                }
                ends[usize::from(read)] += 1;
            }
        }
    }
    println!("the page is back, the deletion stays: {ends:?}");
    // Found by the draw.
    let shift = |at, count, to| Shift { at, count, to };
    stats.case(&Case {
        merges: true,
        org: true,
        orders: vec![vec![3, 7, 99, 99, 5], vec![4, 3, 0, 7, 7]],
        steps: vec![
            Carry(Carried {
                to_at: 3,
                paste_first: true,
                between: 3,
                ..carry("#0", 5, "*0", CarryWhat::Copy)
            }),
            DeletePage("@0"),
            Go(7),
            ShiftHolon("@2", shift(6, 2, 4)),
            Go(6),
            Readable("#0", false),
            Go(5),
            Rest,
            CopyFile("#0", "+0"),
            Wait(13),
            Rest,
            CopyFile("#1", "+3"),
            Wait(6),
            ShiftIn("#0", shift(6, 3, 1)),
            Rest,
            DeletePage("@0"),
            Readable("!0", true),
            Go(1),
            Move {
                page: "@0",
                at: 7,
                to: "@1",
                to_at: 4,
            },
            Go(7),
            Rest,
        ],
    });
    stats.report();
    assert!(ends.iter().all(|times| *times > 0), "{ends:?}");
    assert!(stats.times_excused(super::judge::VALUE_WENT_WITH_THE_ORIGINAL) > 0);
}

/// Holon deleted the page, and a person cuts its lines out of the file into
/// another one: each line that comes back is told, also when the job read a
/// text that no look saw. A file without a line asks before it goes.
fn cut_out_of_the_file_of_a_deleted_page() -> Vec<Step> {
    vec![
        DeletePage("@0"),
        NewPage("c"),
        Holon("@2", Op::Append, 4),
        Carry(Carried {
            to_at: 7,
            between: 3,
            ..carry("#1", 5, "*1", CarryWhat::CutAlone)
        }),
        ShiftIn(
            "#2",
            Shift {
                at: 4,
                count: 2,
                to: 0,
            },
        ),
        Carry(Carried {
            to_at: 7,
            paste_first: true,
            ..carry("#0", 0, "*0", CarryWhat::CutAlone)
        }),
        Edit("#2", Op::Append, 1),
        Carry(Carried {
            to_at: 1,
            paste_first: true,
            ..carry("#0", 6, "*1", CarryWhat::CutWithAllBelow)
        }),
        NewPage("n"),
    ]
}

fn lines_of_a_deleted_page_come_back_with_a_notice(cases: Vec<Vec<Step>>, asks: bool) -> Stats {
    let mut stats = Stats::default();
    for steps in cases {
        let drawn = vec![vec![1, 1, 7, 7, 4], vec![6, 7, 1, 99]];
        for orders in [drawn, vec![ORDERS[3].to_vec()]] {
            stats.case(&Case {
                org: false,
                merges: true,
                orders,
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    let asked = stats.times_excused(super::judge::EMPTIED_FILE_OF_A_DELETED_PAGE);
    assert_eq!(asked > 0, asks, "{asked} files ask");
    stats
}

#[test]
fn files_lines_cut_out_of_the_file_of_a_deleted_page() {
    lines_of_a_deleted_page_come_back_with_a_notice(
        vec![cut_out_of_the_file_of_a_deleted_page()],
        true,
    );
}

#[test]
fn files_lines_cut_out_of_the_file_of_a_deleted_page_with_fewer_steps() {
    let steps = cut_out_of_the_file_of_a_deleted_page();
    // The deletion stays.
    let fewer = (0..1_usize << (steps.len() - 1))
        .filter(|left_out| (1..=3).contains(&left_out.count_ones()))
        .map(|left_out| {
            let stays = |n: usize| n == 0 || left_out >> (n - 1) & 1 == 0;
            let kept = steps.iter().enumerate().filter(|(n, _)| stays(*n));
            kept.map(|(_, step)| step.clone()).collect()
        });
    let stats = lines_of_a_deleted_page_come_back_with_a_notice(fewer.collect(), true);
    assert!(stats.times_excused(super::judge::WENT_INTO_A_DELETED_PAGE) > 0);
}

/// The smallest forms, stopped at each place of the first look.
fn cut_in_the_file_of_a_deleted_page(last: Option<Step>) -> Vec<Vec<Step>> {
    (0..=8)
        .map(|go| {
            let first = [
                Edit(B, Op::Append, 0),
                Go(go),
                DeletePage("@0"),
                Carry(carry(A, 0, B, CarryWhat::CutWithAllBelow)),
            ];
            first.into_iter().chain(last.clone()).collect()
        })
        .collect()
}

#[test]
fn files_all_lines_are_cut_out_of_the_file_of_a_deleted_page() {
    let rest = Carry(carry(A, 0, B, CarryWhat::CutWithAllBelow));
    let cases = cut_in_the_file_of_a_deleted_page(Some(rest));
    lines_of_a_deleted_page_come_back_with_a_notice(cases, true);
}

/// The page comes back with the line that stays, and the cut ones come into the
/// other file while the record of the first one is saved.
#[test]
fn files_all_lines_but_one_are_cut_out_of_the_file_of_a_deleted_page() {
    let cases = cut_in_the_file_of_a_deleted_page(None);
    lines_of_a_deleted_page_come_back_with_a_notice(cases, false);
}

/// A person changed nothing, so the file goes without a question.
#[test]
fn files_the_file_of_a_deleted_page_goes_beside_a_paste_into_another_file() {
    let cases = [
        vec![DeletePage("@0")],
        vec![DeletePage("@0"), Edit(B, Op::Append, 0)],
        vec![Edit(B, Op::Append, 0), DeletePage("@0"), Edit(B, Op::Add, 1)],
    ];
    lines_of_a_deleted_page_come_back_with_a_notice(cases.to_vec(), false);
}

#[test]
fn files_a_stop_between_the_two_reads_of_a_cut_and_paste() {
    let mut cases = Vec::new();
    for paste_first in [false, true] {
        for go in 0..16 {
            let carry = Carried {
                paste_first,
                ..carry(A, 0, B, CUTS[go % 2])
            };
            cases.extend((0..3).map(|older| vec![Carry(carry), Go(go), Crash(older)]));
        }
    }
    in_orders(cases, 3);
}

/// Page p3 stands below the first line of page p1.
const BELOW: Step = NewPageBelow("p1", "c", 0);

/// The line keeps its place in Holon and comes back into its file. The page p3
/// has its file below the first word of the line.
#[test]
fn files_a_line_is_pasted_into_the_page_below_it() {
    let mut cases = Vec::new();
    for what in CUTS {
        for (paste_first, between) in [(false, 0), (true, 0), (true, 6), (false, 6)] {
            let carry = Carry(Carried {
                paste_first,
                between,
                ..carry(A, 0, "a/w1/c.outline", what)
            });
            cases.push(vec![BELOW, Rest, carry]);
            // Holon moves the line, and the page below it goes along.
            let away = Step::Move {
                page: "p1",
                at: 0,
                to: "p2",
                to_at: 0,
            };
            cases.push(vec![BELOW, Rest, carry, away]);
            cases.push(vec![BELOW, Rest, away, carry]);
        }
    }
    all(cases);
}

/// The page lives on with its text, and its file stays.
#[test]
fn files_a_line_goes_and_the_page_below_it_stays() {
    let mut cases = Vec::new();
    for rest in [&[Rest][..], &[]] {
        let delete = Edit(A, Op::Delete, 0);
        cases.push([&[BELOW], rest, &[delete]].concat());
        cases.push([&[BELOW], rest, &[delete, Holon("p3", Op::Append, 0)]].concat());
        cases.push([&[BELOW, NewPageBelow("p1", "d", 1)], rest, &[delete]].concat());
    }
    all(cases);
}

#[test]
fn files_a_line_is_cut_and_the_page_below_it_stays() {
    let mut cases = Vec::new();
    for rest in [&[Rest][..], &[]] {
        for (n, what) in CUTS.into_iter().enumerate() {
            let carry = Carried {
                paste_first: n == 0,
                between: 6 * n,
                ..carry(A, 0, B, what)
            };
            cases.push([&[BELOW], rest, &[Carry(carry)]].concat());
        }
    }
    all(cases);
}

fn stops_while_a_page_leaves(step: Step) {
    let cases = (0..16).map(|go| vec![BELOW, Rest, step, Go(go), Crash(go % 3)]);
    in_orders(cases, 3);
}

#[test]
fn files_a_stop_while_a_page_leaves_a_deleted_line() {
    stops_while_a_page_leaves(Edit(A, Op::Delete, 0));
}

#[test]
fn files_a_stop_while_a_page_leaves_a_cut_line() {
    stops_while_a_page_leaves(Carry(carry(A, 0, B, CarryWhat::CutWithAllBelow)));
}

/// The lower line still waits for its paste when the person deletes the line
/// above it.
#[test]
fn files_the_line_above_a_line_that_waits_goes() {
    let mut cases = Vec::new();
    for wait in [0, 20, 500, 3_000] {
        for below in [None, Some(BELOW)] {
            let mut steps = Vec::from_iter(below);
            steps.extend([
                Rest,
                Edit(A, Op::Delete, 1),
                Wait(wait),
                Edit(A, Op::Delete, 0),
            ]);
            cases.push(steps);
        }
    }
    all(cases);
}

/// EARLYTEXTMOVE1987: the carried line gets a word in Holon at each point of
/// the reads and writes of a cut and paste.
fn typed_into_a_carried_line(to: &'static str, to_at: usize) -> Stats {
    let mut stats = Stats::default();
    let when = [
        Typed::BeforeTheSaves,
        Typed::BetweenTheSaves,
        Typed::AfterTheSaves,
    ];
    for (n, go) in (0..16).flat_map(|go| [0, 1, 2].map(|n| (n, go))) {
        for paste_first in [false, true] {
            // One save has nothing between.
            if to == A && paste_first && n == 1 {
                continue;
            }
            let carried = Carry(Carried {
                paste_first,
                to_at,
                typed: Some(when[n](go)),
                ..carry(A, 0, to, CUTS[(go + n) % 2])
            });
            // The place of the carried line behind the saves.
            let at = match (to == A, CUTS[(go + n) % 2]) {
                (true, CarryWhat::CutAlone) => 2,
                (true, _) => 1,
                (false, _) => 3,
            };
            for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
                // Only a second edit in the file needs a merge.
                let edit = Edit(to, Op::Append, at);
                stats.case(&Case {
                    org,
                    merges,
                    orders: vec![ORDERS[(go + n) % ORDERS.len()].to_vec()],
                    steps: match go % 4 {
                        3 => vec![carried, edit],
                        _ => vec![carried],
                    },
                });
            }
        }
    }
    stats.report();
    stats
}

#[test]
fn files_holon_types_into_a_line_that_goes_to_another_file() {
    let stats = typed_into_a_carried_line(B, 2);
    for told in judge::BOTH_STAND {
        assert!(stats.times_excused(told) > 0, "never came: {told}");
    }
}

/// The word goes into the line below the carried one, and the line above it
/// comes back only as its parent.
#[test]
fn files_holon_types_below_a_line_that_goes_to_another_file() {
    let mut cases = Vec::new();
    for what in CUTS {
        for go in 0..12 {
            let carried = Carry(carry(A, 0, B, what));
            let typed = Holon("p1", Op::Append, 1);
            cases.push(vec![typed, Go(go), carried]);
            cases.push(vec![carried, Go(go), typed]);
        }
    }
    let stats = in_orders(cases, 1);
    assert!(stats.times_excused(judge::PARENT_STANDS) > 0, "never came");
}

#[test]
fn files_holon_types_into_a_line_that_goes_to_another_place_of_its_file() {
    _ = typed_into_a_carried_line(A, 1);
}

/// EARLYTEXTMOVE1987: Holon wrote a word into the file, and the person carries
/// the text from before it. Holon takes the cut in before it reads the paste,
/// or sees both files at once. With `edit` the person changes the pasted line
/// too, and a plain cut has no paste.
#[test]
fn files_the_older_text_of_a_cut_line_is_pasted() {
    let mut stats = Stats::default();
    let edits = [None, Some(Op::Append), Some(Op::Replace)];
    for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
        for order in [&[99, 99, 6, 7, 2, 99, 4][..], &[4, 3, 99, 4], &[0]] {
            let mut case = |steps| {
                stats.case(&Case {
                    org,
                    merges,
                    orders: vec![order.to_vec()],
                    steps,
                });
            };
            for (what, between) in CUTS.into_iter().flat_map(|c| [(c, 0), (c, 20)]) {
                for (paste_first, edit) in [false, true]
                    .into_iter()
                    .flat_map(|p| edits.map(|e| (p, e)))
                {
                    let carried = Carry(Carried {
                        to_at: 5,
                        between,
                        paste_first,
                        typed: Some(Typed::BeforeTheSaves(16)),
                        ..carry(A, 0, B, what)
                    });
                    if edit.is_none() {
                        case(vec![carried, Rest]);
                    }
                    let edit = edit.map(|op| Edit(B, op, 3));
                    case([carried].into_iter().chain(edit).collect());
                }
            }
            let typed = [Holon("p1", Op::Append, 0), Go(16)];
            case([&typed[..], &[Edit(A, Op::Delete, 0)]].concat());
        }
        // The write of the word ends at different moments of these orders.
        for order in [&[0][..], &[1], &[99], &[99, 4, 0], &[5, 99, 5, 2, 1, 1]] {
            for (what, paste_first) in CUTS.into_iter().flat_map(|c| [(c, false), (c, true)]) {
                stats.case(&Case {
                    org,
                    merges,
                    orders: vec![order.to_vec()],
                    steps: vec![Carry(Carried {
                        to_at: 1,
                        paste_first,
                        typed: Some(Typed::BeforeTheSaves(13)),
                        ..carry(A, 0, B, what)
                    })],
                });
            }
        }
    }
    let older = stats.done.get(PASTED_OLDER).copied().unwrap_or(0);
    assert!(older > 0, "no pasted text was older");
    stats.report();
}

/// EARLYTEXTMOVE1987 with a stop between the cut and the paste, and with the
/// word of Holon in a line that is cut together with the one above it.
#[test]
fn files_the_older_text_of_a_child_or_after_a_stop_is_pasted() {
    let mut stats = Stats::default();
    for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
        for order in [&[99, 99, 6, 7, 2, 99, 4][..], &[4, 3, 99, 4], &[0]] {
            for (what, stop) in CUTS
                .into_iter()
                .flat_map(|c| [None, Some(0), Some(1)].map(|stop| (c, stop)))
            {
                for (paste_first, between) in [false, true]
                    .into_iter()
                    .flat_map(|p| [(p, 0), (p, 20)])
                {
                    stats.case(&Case {
                        org,
                        merges,
                        orders: vec![order.to_vec()],
                        steps: vec![Carry(Carried {
                            to_at: 5,
                            between,
                            paste_first,
                            typed: Some(Typed::IntoTheLast { go: 16, stop }),
                            ..carry(A, 0, B, what)
                        })],
                    });
                }
            }
        }
    }
    let older = stats.done.get(PASTED_OLDER).copied().unwrap_or(0);
    assert!(older > 0, "no pasted text was older");
    let lost = stats.times_excused(OLDER_AFTER_A_STOP);
    assert!(lost > 0, "no stop lost a word that an older text lacks");
    println!("OLDER_AFTER_A_STOP {lost}, PASTED_OLDER {older}");
    stats.report();
}

/// EARLYPAGEMOVE1987: Holon moves a page below another one at each point of a
/// new name of its file.
#[test]
fn files_a_file_gets_a_name_while_holon_moves_its_page() {
    let mut stats = Stats::default();
    let under = Under("p1", "p2");
    for go in 0..12 {
        for (n, name) in ["d.outline", "f/d.outline"].into_iter().enumerate() {
            let rename = Rename(A, name);
            for steps in [
                vec![under, Go(go), rename],
                vec![rename, Go(go), under],
                vec![under, Go(go), rename, Edit(name, Op::Append, 0)],
            ] {
                for org in [false, true] {
                    stats.case(&Case {
                        org,
                        merges: true,
                        orders: vec![ORDERS[(go + n) % ORDERS.len()].to_vec()],
                        steps: steps.clone(),
                    });
                }
            }
        }
    }
    stats.report();
}

#[test]
fn files_a_line_is_copied_into_another_file() {
    all([vec![Carry(carry(A, 2, B, CarryWhat::Copy))]]);
}

#[test]
fn files_holon_moves_a_line_to_another_page() {
    let moves = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 2,
    };
    all([vec![moves], vec![moves, Edit(B, Op::Append, 0)]]);
}

/// The file of the new page is gone, and Holon asks about it.
#[test]
fn files_holon_moves_a_line_to_a_page_that_waits_for_an_answer() {
    let moves = Move {
        page: "p2",
        at: 0,
        to: "p1",
        to_at: 0,
    };
    let case = vec![Holon("p1", Op::Append, 0), DeleteFile(A), Rest, moves, Rest];
    let stats = in_orders(vec![case], 3);
    let waits = stats.excused.get(super::judge::WAITS_FOR_AN_ANSWER);
    assert!(waits.is_some_and(|n| *n > 0), "{:?}", stats.excused);
}

/// LOSTMOVE1987: the file of the old page is saved before Holon wrote the move,
/// and the store goes back.
#[test]
fn files_a_line_that_holon_moved_goes_back_with_the_store() {
    let moves = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 2,
    };
    let mut cases = Vec::new();
    for go in 0..12 {
        cases.extend((0..3).map(|older| vec![moves, Edit(A, Op::Append, 1), Go(go), Crash(older)]));
    }
    let stats = in_orders(cases, 3);
    assert!(
        stats
            .excused
            .get(super::judge::LOST_MOVE)
            .is_some_and(|n| *n > 0),
        "{:?}",
        stats.excused
    );
}

/// Holon wrote the line into the file of the new page, and stops before the
/// file of the old page is written: two files show it, and the store on the
/// disk can be from before the move, or from before the line. The person copied
/// nothing.
#[test]
fn files_a_stop_between_the_two_writes_of_a_move_of_holon() {
    let moves = |at| Move {
        page: "p1",
        at,
        to: "p2",
        to_at: 2,
    };
    let mut cases = Vec::new();
    for (first, at) in [(None, 0), (Some(Edit(A, Op::Add, 2)), 3)] {
        let before = Vec::from_iter(first.into_iter().chain([Rest]));
        for go in 0..16 {
            cases.extend(
                (0..3).map(|older| [&before[..], &[moves(at), Go(go), Crash(older)]].concat()),
            );
        }
    }
    let stats = in_orders(cases, 3);
    assert!(
        stats
            .excused
            .get(super::judge::LOST_NEW_MOVE)
            .is_some_and(|n| *n > 0),
        "{:?}",
        stats.excused
    );
}

/// The store on the disk has the last word: the line stays where it was moved
/// back to, though the file of the other page shows it from an open write.
#[test]
fn files_holon_moves_a_line_there_and_back_and_stops() {
    let there = Move {
        page: "p1",
        at: 0,
        to: "p2",
        to_at: 2,
    };
    let back = Move {
        page: "p2",
        at: 3,
        to: "p1",
        to_at: 0,
    };
    let cases = (0..16).map(|go| vec![there, Go(go), back, Go(go % 4), Crash(0)]);
    in_orders(cases, 3);
}

#[test]
fn files_a_file_gets_a_free_name() {
    all([
        vec![Rename(A, C)],
        vec![Rename(A, C), Lose],
        vec![Rename(A, "f/d.outline"), Holon("p1", Op::Replace, 0)],
        vec![Rename(A, "f/d.outline"), Rest, Holon("p1", Op::Replace, 0)],
        vec![Rename(A, "f/d.outline"), DeletePage("p1")],
        vec![Holon("p1", Op::Replace, 0), Rename(A, "f/d.outline")],
        vec![DeletePage("p1"), Rename(A, "f/d.outline")],
    ]);
}

fn each_step_did(stats: &Stats) {
    let idle = |name: &&String| name.ends_with("did nothing");
    assert_eq!(stats.done.keys().find(idle), None);
}

/// One change of page p1 in Holon each: a word, another place in the page, the
/// same with a page below the line, a deletion, and an indentation.
fn changes_in_holon() -> [Vec<Step>; 6] {
    let to_place = |at, to_at| Move {
        page: "p1",
        at,
        to: "p1",
        to_at,
    };
    let up = Shift {
        at: 2,
        count: 1,
        to: 0,
    };
    [
        vec![Holon("p1", Op::Append, 0)],
        vec![ShiftHolon("p1", up)],
        vec![BELOW, Rest, to_place(0, 0)],
        vec![Holon("p1", Op::Delete, 1)],
        vec![to_place(2, 1)],
        vec![Move {
            page: "p1",
            at: 0,
            to: "p2",
            to_at: 2,
        }],
    ]
}

/// TYPEDRENAME: a changed and a new line of Holon, and a program that saves the
/// file and renames it, at each point of the open write.
#[test]
fn files_typed_rename() {
    let mut cases = Vec::new();
    for go in 0..14 {
        for line in [0, 2] {
            cases.push(vec![
                Holon("p1", Op::Append, 0),
                Holon("p1", Op::Add, 2),
                Go(go),
                Edit(A, Op::Append, line),
                Rename(A, C),
            ]);
        }
        for change in changes_in_holon() {
            let then = [Go(go), Edit(A, Op::Append, 0), Rename(A, D)];
            cases.push([&change[..], &then].concat());
        }
    }
    each_step_did(&in_orders(cases, 3));
}

/// OPENGONE: with an open write of Holon, the rename comes 0, 1 or 2 ms after
/// the save, and a read can find no file at the old path. The same directly
/// after a change of Holon alone (#2243).
#[test]
fn files_open_gone() {
    let mut cases = Vec::new();
    for ms in 0..3 {
        for (go, later) in [
            (0, 0),
            (0, 1),
            (3, 0),
            (3, 2),
            (6, 0),
            (6, 1),
            (9, 0),
            (12, 0),
        ] {
            cases.push(vec![
                Holon("p1", Op::Append, 0),
                Go(go),
                Edit(A, Op::Append, 2),
                Go(later),
                Wait(ms),
                Rename(A, C),
            ]);
            for change in changes_in_holon() {
                let then = [Go(go + later), Wait(ms), Rename(A, D)];
                cases.push([&change[..], &then].concat());
            }
        }
    }
    each_step_did(&in_orders(cases, 3));
}

/// OWEDWRITE1987: a page waits for the name of another one, and Holon moves a
/// line from it to that page or back.
#[test]
fn files_a_line_moves_while_its_page_waits_for_a_name() {
    let mut cases = Vec::new();
    for at in [0, 2, 4] {
        let away = Move {
            page: "p1",
            at,
            to: "p2",
            to_at: 0,
        };
        let back = Move {
            page: "p2",
            at: 0,
            to: "p1",
            to_at: 0,
        };
        let name = Name("p1", "b");
        cases.push(vec![name.clone(), away.clone()]);
        cases.push(vec![name.clone(), Rest, away.clone()]);
        cases.push(vec![name.clone(), Rest, away, Rest, back.clone()]);
        cases.push(vec![name, Rest, back, Rest, Rename(B, D)]);
    }
    each_step_did(&in_orders(cases, ORDERS.len()));
}

/// RENAMECHAIN, and the exchange of two names.
#[test]
fn files_rename_chain() {
    let chain = |between| vec![Rename(B, C), Go(between), Rename(A, B)];
    all([
        chain(0),
        chain(1),
        chain(4),
        vec![Rename(B, C), Rename(A, B), Lose],
        vec![
            Holon("p1", Op::Append, 0),
            Holon("p2", Op::Append, 0),
            Rename(B, C),
            Rename(A, B),
        ],
        vec![Exchange(A, B)],
        vec![Exchange(A, B), Holon("p1", Op::AddBelow, 0)],
        vec![Exchange(A, B), Holon("p2", Op::AddBelow, 0)],
        vec![Holon("p1", Op::Replace, 0), Exchange(A, B)],
        vec![Rename(A, B)],
    ]);
}

/// UNREADABLE: a page file goes, or gets a new name, while a file cannot be
/// read.
#[test]
fn files_unreadable() {
    // A new file that nobody can ever read.
    let beside = |then: Vec<Step>| {
        let new = vec![NewFile(C, None), Readable(C, false), Rest];
        [new, then].concat()
    };
    let over_unread = |then: Vec<Step>| {
        let over = vec![
            Rename(A, B),
            Name("p2", "d"),
            Readable(B, false),
            Holon("p1", Op::Replace, 1),
        ];
        [over, then].concat()
    };
    all([
        vec![Readable(B, false), Rest, Readable(B, true)],
        // Holon cannot write the page: one notice, until it can (#2237).
        vec![
            Readable(B, false),
            Holon("p2", Op::Append, 0),
            Rest,
            Readable(B, true),
        ],
        vec![
            Readable(B, false),
            Rest,
            Holon("p2", Op::Delete, 1),
            Rest,
            Crash(0),
            Rest,
            Readable(B, true),
        ],
        vec![Holon("p2", Op::Append, 0), Go(3), Readable(B, false)],
        vec![Readable(B, false), Rest, Name("p2", "d"), Rest],
        vec![Readable(B, false), DeleteFile(A)],
        // Nobody can tell that the file of p1 went over the one of p2.
        over_unread(vec![]),
        over_unread(vec![Rest, Readable(B, true), Rest]),
        vec![
            Readable(B, false),
            Rest,
            DeleteFile(A),
            Rest,
            Readable(B, true),
        ],
        vec![Rename(A, C), Readable(C, false), Go(9), Readable(C, true)],
        vec![Rename(A, C), Readable(C, false), Rest, Readable(C, true)],
        vec![Readable(A, false), NewPage("a"), Rest, Rename(A, C)],
        // The notice of the page that waits ends when it gets the path.
        vec![
            Readable(A, false),
            NewPage("a"),
            Rest,
            Rename(A, C),
            Rest,
            Readable(C, true),
            Rest,
        ],
        vec![Readable(A, false), NewPage("a"), Rest, DeleteFile(A)],
        vec![Readable(A, false), Rest, NewPage("a"), Readable(A, true)],
        beside(vec![DeleteFile(A)]),
        beside(vec![DeleteFile(A), Rest, Crash(0), Rest]),
        beside(vec![DeleteFile(A), Crash(0), Rest]),
        beside(vec![Crash(0), DeleteFile(A), Rest]),
        beside(vec![DeleteFile(A), Rest, Readable(C, true)]),
        vec![NewFile(C, None), Rest, DeleteFile(A)],
        vec![
            Rename(A, C),
            Readable(C, false),
            Rest,
            Crash(0),
            Rest,
            Readable(C, true),
            Rest,
        ],
        vec![
            CopyFile(A, C),
            Rest,
            Readable(C, false),
            DeleteFile(A),
            Rest,
            Readable(C, true),
        ],
    ]);
}

/// A conflict file of a program that syncs folders: before the start of the
/// next process or while Holon runs, with and without the page.
#[test]
fn files_a_conflict_file() {
    all([
        vec![Conflict(A, true), Rest, Conflict("", false)],
        vec![Conflict(A, true), Conflict("", false)],
        vec![Conflict(A, true), Crash(0), Rest, Conflict("", false)],
        vec![Conflict(A, true), Lose, Rest, Conflict("", false), Lose],
        vec![Conflict(A, true), DeleteFile(A), Rest],
        vec![Conflict(A, true), Rest, DeleteFile(A)],
        vec![DeleteFile(A), Conflict(B, true), Go(9), Rename(B, C)],
        vec![Conflict(A, true), Rest, DeletePage("p1")],
        vec![Conflict(A, true), Edit(A, Op::Append, 1), Go(9)],
        vec![CopyFile(A, C), Rest, Conflict(A, true), Rest],
    ]);
}

/// The placeholder of a cloud drive: the page is never gone.
#[test]
fn files_a_placeholder() {
    all([
        vec![Placeholder(A, true), Rest, Placeholder("", false)],
        vec![Placeholder(A, true), Placeholder("", false)],
        vec![Placeholder(A, true), Crash(0), Rest, Placeholder("", false)],
        vec![Placeholder(A, true), Lose, Rest, Placeholder("", false)],
        vec![
            Placeholder(A, true),
            Rest,
            Holon("p1", Op::Append, 1),
            Rest,
            Placeholder("", false),
        ],
        vec![Placeholder(A, true), Holon("p1", Op::Append, 1), Go(9)],
        vec![Edit(A, Op::Append, 1), Go(3), Placeholder(A, true)],
        vec![
            Placeholder(B, true),
            DeleteFile(A),
            Rest,
            Placeholder("", false),
        ],
        vec![
            Placeholder(A, true),
            Rest,
            Rename(A, C),
            Placeholder("", false),
        ],
    ]);
}

/// Only the placeholder of the file of p2 is here, and a new page gets its name.
#[test]
fn files_a_new_page_has_the_path_of_a_placeholder() {
    all([
        vec![Placeholder(B, true), Rest, NewPage("b"), Rest],
        vec![Placeholder(B, true), NewPage("b"), Rest],
        vec![
            Placeholder(B, true),
            Rest,
            NewPage("b"),
            Rest,
            Placeholder("", false),
            Rest,
        ],
        vec![NewPage("b"), Rest, Placeholder(B, true), Rest],
        vec![
            NewPage("b"),
            Rest,
            Placeholder(B, true),
            Rest,
            Rename(B, D),
            Placeholder("", false),
            Rest,
        ],
    ]);
}

/// A folder that nobody can list: no page in it is gone.
#[test]
fn files_a_closed_folder() {
    let inside = |steps: &[Step]| [&[Rename(A, "f/d.outline"), Rest][..], steps].concat();
    all([
        inside(&[Closed("f", true), Rest, Closed("f", false)]),
        inside(&[Closed("f", true), Closed("f", false)]),
        inside(&[Closed("f", true), Crash(0), Rest, Closed("f", false)]),
        inside(&[
            Closed("f", true),
            Holon("p1", Op::Append, 1),
            Rest,
            Closed("f", false),
        ]),
        inside(&[Closed("f", true), DeleteFile(B), Rest, Closed("f", false)]),
        inside(&[Conflict("f/d.outline", true), Closed("f", true), Rest]),
        inside(&[Conflict("f/d.outline", true), Rest, Closed("f", true), Rest]),
        inside(&[Closed("f", true), Rename(B, "f/d.outline"), Rest]),
    ]);
}

/// UNREADSWAP1987: the page moves to B while its old file cannot be read, and a
/// deletion holds as after an exchange that is read at once.
#[test]
fn files_a_page_moves_away_from_an_unreadable_file() {
    let then: [&[Step]; 7] = [
        &[Edit(B, Op::Delete, 1)],
        &[Edit(B, Op::Delete, 1), Holon("p1", Op::Append, 2)],
        &[Edit(B, Op::Append, 1)],
        &[Holon("p1", Op::Delete, 1)],
        &[DeletePage("p1")],
        &[DeletePage("p1"), Rest],
        &[Edit(B, Op::Add, 2), DeletePage("p1")],
    ];
    let mut cases = Vec::new();
    for then in then {
        let with =
            |before: &[Step], after: &[Step]| [&[Exchange(A, B)], before, then, after].concat();
        cases.push(with(&[], &[]));
        cases.push(with(&[Readable(A, false), Rest], &[Readable(A, true)]));
        cases.push(with(
            &[Readable(A, false), Rest],
            &[Rest, Readable(A, true)],
        ));
    }
    all(cases);
}

/// A copy that Holon saw beside its file stays an old copy when the file cannot
/// be read later.
#[test]
fn files_an_old_copy_beside_an_unreadable_file() {
    all([
        vec![
            CopyFile(A, C),
            Rest,
            Holon("p1", Op::Add, 1),
            Rest,
            Readable(A, false),
            Rest,
            DeleteFile(A),
        ],
        vec![
            CopyFile(A, C),
            Rest,
            Holon("p1", Op::Add, 1),
            Rest,
            Readable(A, false),
            Edit(C, Op::Append, 0),
            Rest,
            DeleteFile(A),
        ],
    ]);
}

/// OLDCOPY: the copy is seen first, last, alone, and without a line that Holon
/// changes.
#[test]
fn files_old_copy() {
    all([
        vec![CopyFile(A, C)],
        vec![CopyFile(A, C), Rename(A, D)],
        vec![CopyFile(A, C), Rest, Rename(A, D)],
        vec![CopyFile(A, C), Rest, Rename(A, D), Lose],
        vec![Rename(A, D), CopyFile(D, A)],
        vec![CopyFile(A, C), Edit(A, Op::Append, 0), DeleteFile(A)],
        vec![CopyFile(A, C), Holon("p1", Op::Delete, 1), Rename(A, D)],
        vec![CopyFile(A, C), Rest, DeleteFile(A)],
        vec![CopyFile(A, C), Rest, Rename(C, D), NewFile(C, None)],
        vec![CopyFile(A, C), Rest, DeleteFile(C), NewFile(C, None)],
        vec![CopyFile(A, C), Rest, DeleteFile(C), Rest, NewFile(C, None)],
        vec![
            CopyFile(A, C),
            Edit(C, Op::Delete, 2),
            Rest,
            Holon("p1", Op::Append, 2),
            DeleteFile(A),
        ],
    ]);
}

#[test]
fn files_a_folder_gets_another_name() {
    let folder = |mut then: Vec<Step>| {
        let mut steps = vec![Rename(A, "f/a.outline"), Rename(B, "f/b.outline"), Rest];
        steps.append(&mut then);
        steps
    };
    all([
        folder(vec![RenameFolder("f", "g")]),
        folder(vec![RenameFolder("f", "g"), Lose]),
        folder(vec![
            Holon("p1", Op::Append, 0),
            Go(4),
            RenameFolder("f", "g"),
        ]),
    ]);
}

#[test]
fn files_a_file_is_deleted() {
    all([
        vec![DeleteFile(A)],
        vec![Holon("p1", Op::Append, 0), DeleteFile(A)],
        vec![Holon("p1", Op::Append, 0), Go(5), DeleteFile(A)],
        vec![
            Move {
                page: "p2",
                at: 1,
                to: "p1",
                to_at: 0,
            },
            DeletePage("p1"),
            Rest,
            Edit(B, Op::AddBelow, 2),
            Crash(2),
        ],
    ]);
}

/// GOINGNOTICE1987: a person deletes the file, and a placeholder keeps the page
/// in the store, with a stop between the two or without one. The notice stands
/// until the placeholder is gone.
#[test]
fn files_a_page_cannot_leave_the_store_after_its_file_went() {
    let mut cases = Vec::new();
    for go in 0..14 {
        let gone = [DeleteFile(A), Go(go)];
        let held = [Placeholder(B, true), Rest, Placeholder("", false)];
        cases.push([&gone[..], &held].concat());
        cases.push([&gone[..], &[Crash(0)], &held].concat());
    }
    let stats = stats_of(cases, 3);
    let told = stats.times_excused(super::judge::CANNOT_GO);
    stats.report();
    assert!(told > 0, "no page had to wait");
}

#[test]
fn files_holon_deletes_a_page() {
    all([
        vec![DeletePage("p1")],
        vec![DeletePage("p1"), Edit(A, Op::Append, 0)],
    ]);
}

#[test]
fn files_a_new_page_in_holon() {
    all([
        vec![NewPage("c")],
        vec![NewPage("c"), NewPage("c more")],
        vec![NewPage("a")],
        vec![
            NewPage("c"),
            Go(5),
            Edit(A, Op::Append, 0),
            Rest,
            NewPage("d"),
        ],
        vec![NewPage("c"), Rest, Edit(C, Op::Append, 0)],
        vec![NewPage("c"), Go(3), DeletePage("p3")],
        vec![NewPage("c"), NewFile(C, None)],
        vec![NewPage("c"), Rename(A, C)],
        vec![NewPage("c"), Go(6), Crash(1)],
    ]);
}

/// The new page waits until the old one has ended: its deletion, or the
/// question about it when Holon changed it. An answer that brings the old page
/// back finds its path taken.
#[test]
fn files_a_new_page_at_the_path_of_a_deleted_file() {
    for (n, org, news) in (0..ORDERS.len()).flat_map(|n| {
        [(false, false), (false, true), (true, false), (true, true)]
            .map(|(org, news)| (n, org, news))
    }) {
        let change = news.then_some(Holon("p1", Op::Append, 0));
        let steps: Vec<Step> = (change.into_iter())
            .chain([NewPage("a"), DeleteFile(A), Rest])
            .collect();
        let case = format!("org {org}, order {:?}, {steps:?}", ORDERS[n]);
        let mut files = Files::new(org, ORDERS[n]);
        let seen = (files.run(&steps)).unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
        let names = |seen: &Seen, page: &str| -> Vec<String> {
            let named = |f: &VaultFile| {
                f.page
                    .as_ref()
                    .is_some_and(|p| p.0.as_deref() == Some(page))
            };
            let files = seen.files.iter().filter(|(_, f)| named(f));
            files.map(|(name, _)| name.clone()).collect()
        };
        let old = About::Page(EntityUri::block("p1"));
        assert_eq!(names(&seen, "p3"), [A], "{case}: {seen:?}");
        assert_eq!(seen.store.contains_key("p1"), news, "{case}: {seen:?}");
        let [notice] = &seen.notices[..] else {
            assert!(!news && seen.notices.is_empty(), "{case}: {seen:?}");
            continue;
        };
        assert!(news && notice.about == old, "{case}: {seen:?}");
        let question = notice
            .question
            .clone()
            .expect("a question about the old page");
        files.tell(Event::Answer(
            question.asked,
            Answer {
                choice: Choice::RewriteFromStore,
                saw: question.saw,
                by: By::User,
            },
        ));
        let seen = (files.rest()).unwrap_or_else(|broken| panic!("{case}, answered: {broken:?}"));
        assert_eq!(names(&seen, "p3"), [A], "{case}, answered: {seen:?}");
        assert!(seen.store.contains_key("p1"), "{case}, answered: {seen:?}");
        let told = seen.notices.iter().any(|n| n.about == old);
        assert!(
            told || !names(&seen, "p1").is_empty(),
            "{case}, answered: {seen:?}"
        );
    }
}

/// A new file: alone, at the path of a deleted one, two with one page, and
/// with a line of an old page.
#[test]
fn files_a_new_file() {
    let line = |what| Carry(carry(A, 0, C, what));
    all([
        vec![NewFile(C, None)],
        vec![NewFile(C, Some("n1"))],
        vec![NewFile(C, None), NewFile(D, None)],
        vec![NewFile(C, Some("n1")), NewFile(D, Some("n1"))],
        vec![NewFile(C, None), DeleteFile(A)],
        vec![DeleteFile(A), NewFile(A, None)],
        vec![DeleteFile(A), Go(4), NewFile(A, Some("n1"))],
        vec![DeleteFile(A), Rest, NewFile(A, None)],
        vec![NewFile(C, None), Go(3), Edit(C, Op::Append, 0)],
        vec![NewFile(C, None), Go(5), Rename(C, D)],
        vec![NewFile(C, None), Go(7), DeleteFile(C)],
        vec![NewFile(C, None), line(CarryWhat::CutAlone)],
        vec![NewFile(C, None), Go(6), Crash(1)],
        vec![NewFile(C, None), Lose],
        vec![Rename(B, D), NewFile(B, None), DeleteFile(D)],
        vec![
            NewFile(C, None),
            Carry(carry(C, 0, B, CarryWhat::CutWithAllBelow)),
            Rename(C, A),
        ],
    ]);
}

/// A line goes out of a new file at each point of its take-in and of the write
/// of the new ids.
#[test]
fn files_a_line_goes_out_of_a_new_file() {
    let mut cases = Vec::new();
    for go in 0..16 {
        for (n, what) in CUTS.into_iter().enumerate() {
            let carry = Carried {
                paste_first: (go + n) % 2 == 0,
                ..carry(C, 0, A, what)
            };
            cases.push(vec![NewFile(C, Some("n1")), Go(go), Carry(carry)]);
        }
    }
    in_orders(cases, 2);
}

/// A name in Holon alone, with a word more, the one of another page, and
/// against a new name of the file.
#[test]
fn files_a_page_gets_another_name() {
    all([
        vec![Name("p1", "a more")],
        vec![Name("p1", "d")],
        vec![Name("p1", "d"), Rest, Edit(A, Op::Append, 0)],
        vec![Name("p1", "b")],
        vec![Name("p1", "d"), Rename(A, C)],
        vec![Rename(A, C), Rest, Name("p1", "d")],
        vec![Name("p1", "a more"), Go(5), Crash(0)],
    ]);
}

/// A file that was deleted comes back as it was, before and after its page
/// went, and after a change in Holon.
#[test]
fn files_a_deleted_file_comes_back() {
    all([
        vec![DeleteFile(A), BringBack],
        vec![DeleteFile(A), Go(4), BringBack],
        vec![DeleteFile(A), Go(12), BringBack],
        vec![DeleteFile(A), Rest, BringBack],
        vec![DeleteFile(A), Holon("p1", Op::Append, 0), Rest, BringBack],
        vec![Holon("p1", Op::Append, 0), DeleteFile(A), BringBack],
        vec![DeleteFile(A), Rest, BringBack, Rest, DeleteFile(A)],
        vec![Holon("p1", Op::Delete, 0), DeleteFile(A), BringBack],
        vec![Holon("p1", Op::Replace, 1), DeleteFile(A), BringBack],
        vec![
            Edit(A, Op::Append, 0),
            Holon("p1", Op::Delete, 0),
            DeleteFile(A),
            BringBack,
        ],
        vec![Edit(A, Op::Append, 0), Holon("p1", Op::Delete, 0)],
        vec![
            Edit(A, Op::Append, 1),
            Holon("p1", Op::Replace, 1),
            DeleteFile(A),
            BringBack,
        ],
        vec![Holon("p1", Op::Delete, 0), DeleteFile(A), Go(15), BringBack],
        vec![DeletePage("p1"), DeleteFile(A), BringBack],
        vec![
            Edit(A, Op::Append, 0),
            DeletePage("p1"),
            DeleteFile(A),
            BringBack,
        ],
        vec![DeletePage("p1"), DeleteFile(A), Rest, BringBack],
        vec![DeleteFile(A), Rest, BringBack, Hang],
        vec![
            DeleteFile(A),
            Go(11),
            BringBack,
            Holon("p1", Op::Replace, 0),
        ],
        vec![DeleteFile(A), Go(13), BringBack, Readable(A, false)],
    ]);
}

/// Six files come, go and come again, each time at one moment.
#[test]
fn files_many_files_at_one_moment() {
    all([
        vec![Checkout(true)],
        vec![Checkout(true), Rest, Checkout(false)],
        vec![Checkout(true), Rest, Checkout(false), Rest, Checkout(true)],
        vec![Checkout(true), Rest, Checkout(false), Go(9), Checkout(true)],
        vec![Checkout(true), Go(9), Checkout(false)],
        vec![Checkout(true), Rest, Checkout(false), DeleteFile(A), Lose],
        vec![
            Checkout(true),
            Rest,
            Checkout(false),
            Edit(A, Op::Append, 0),
            NewFile(C, None),
        ],
    ]);
}

#[test]
fn files_a_file_gets_another_name_beside_the_deletion_of_its_page() {
    const E: &str = "f/d.outline";
    let rename = [Rename(A, E), DeletePage("p1")];
    let edit = Edit(A, Op::Append, 0);
    let mut cases = vec![
        rename.to_vec(),
        vec![DeletePage("p1"), Rename(A, E)],
        vec![rename[0], Lose, rename[1]],
        vec![edit, rename[0], rename[1]],
        vec![edit, DeletePage("p1"), Rename(A, E)],
        vec![rename[0], Edit(E, Op::Append, 0), rename[1]],
        vec![rename[0], rename[1], Edit(E, Op::Append, 0)],
        vec![rename[0], rename[1], Crash(0)],
        vec![rename[0], rename[1], Go(6), Crash(0)],
        vec![DeletePage("p1"), DeleteFile(A)],
        vec![CopyFile(A, E), Rest, DeletePage("p1"), DeleteFile(A)],
        vec![CopyFile(A, E), Rest, DeleteFile(A), DeletePage("p1")],
        vec![CopyFile(A, E), Rest, DeletePage("p1")],
        vec![CopyFile(A, E), DeletePage("p1")],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            DeletePage("p1"),
        ],
        vec![CopyFile(A, E), Edit(E, Op::Append, 0), DeletePage("p1")],
        vec![
            CopyFile(A, E),
            Rest,
            DeletePage("p1"),
            Edit(E, Op::Append, 0),
        ],
        vec![CopyFile(A, E), Rest, DeletePage("p1"), Go(6), Crash(0)],
        vec![CopyFile(A, E), Rest, DeletePage("p1"), Crash(0)],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            DeletePage("p1"),
            Crash(0),
        ],
        vec![CopyFile(A, E), Rest, edit, DeletePage("p1"), DeleteFile(A)],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            DeletePage("p1"),
            DeleteFile(A),
        ],
        vec![
            CopyFile(A, E),
            Edit(E, Op::Append, 0),
            Rest,
            Lose,
            DeleteFile(A),
        ],
    ];
    cases.extend((1..8).map(|go| vec![DeletePage("p1"), Go(go), Rename(A, E)]));
    all(cases);
}

/// Five lines below page p1, four of them side by side.
fn more_lines() -> Vec<Step> {
    vec![Edit(A, Op::Add, 2), Edit(A, Op::Add, 2), Rest]
}

fn each_shift() -> impl Iterator<Item = Shift> {
    let places = (0..4).flat_map(|to| [(0, to), (2, to), (3, to), (4, to)]);
    places.flat_map(|(at, to)| (1..=3).map(move |count| Shift { at, count, to }))
}

/// BLOCKORDER1987: one side moves one, two or three neighbours up or down.
#[test]
fn files_neighbours_move_in_a_file() {
    let cases = each_shift().map(|shift| [more_lines(), vec![ShiftIn(A, shift)]].concat());
    in_orders(cases, 1);
}

#[test]
fn files_neighbours_move_in_holon() {
    let cases = each_shift().map(|shift| [more_lines(), vec![ShiftHolon("p1", shift)]].concat());
    in_orders(cases, 1);
}

#[test]
fn files_neighbours_move_on_both_sides() {
    let cases = each_shift().step_by(5).flat_map(|shift| {
        let other = Shift {
            at: 3,
            count: 2,
            to: 0,
        };
        let both = vec![ShiftIn(A, shift), ShiftHolon("p1", other)];
        let beside = vec![ShiftIn(A, shift), Holon("p1", Op::Append, 3)];
        [both, beside].map(|steps| [more_lines(), steps].concat())
    });
    in_orders(cases, 2);
}

#[test]
fn files_a_renamed_file_names_its_page() {
    all([
        vec![Rename(A, C), Rest, Called("p1", "c")],
        vec![Rename(A, C), Lose, Rest, Called("p1", "c")],
        vec![
            Edit(A, Op::Append, 0),
            Rename(A, C),
            Rest,
            Called("p1", "c"),
        ],
        vec![Rename(A, C), Rest, Rename(C, A), Rest, Called("p1", "a")],
        vec![Rename(A, C), Crash(0), Rest, Called("p1", "c")],
    ]);
}

#[test]
fn files_a_page_with_a_new_title_names_its_file() {
    let mut cases = vec![
        vec![Name("p1", "c"), Rest, Called("p1", "c")],
        vec![
            Name("p1", "c"),
            Holon("p1", Op::Add, 2),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Edit(A, Op::Append, 0),
            Name("p1", "c"),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Name("p1", "c"),
            Rest,
            Name("p1", "a"),
            Rest,
            Called("p1", "a"),
        ],
    ];
    for between in 0..=12 {
        cases.push(vec![
            Name("p1", "c"),
            Go(between),
            Crash(0),
            Rest,
            Called("p1", "c"),
        ]);
        cases.push(vec![
            Name("p1", "c"),
            Go(between),
            Edit(A, Op::Append, 0),
            Rest,
            Called("p1", "c"),
        ]);
    }
    in_orders(cases, 3);
}

/// The path is free again when the page there goes or gets another name.
#[test]
fn files_a_page_waits_for_the_name_of_another_one() {
    let waits = |more: Vec<Step>| [vec![Name("p1", "b"), Rest], more].concat();
    all([
        waits(vec![DeletePage("p2"), Rest, Called("p1", "b")]),
        waits(vec![
            Rename(B, D),
            Rest,
            Called("p1", "b"),
            Called("p2", "d"),
        ]),
        waits(vec![
            Name("p2", "c"),
            Rest,
            Called("p1", "b"),
            Called("p2", "c"),
        ]),
        waits(vec![Name("p1", "a"), Rest, Called("p1", "a")]),
        waits(vec![
            Edit(A, Op::Append, 0),
            Rest,
            Rename(B, D),
            Rest,
            Called("p1", "b"),
        ]),
        waits(vec![Crash(0), Rest, Rename(B, D), Rest, Called("p1", "b")]),
        waits(vec![Rename(A, C), Rest]),
        vec![Name("p1", "b"), Name("p2", "a"), Rest, Rename(B, D), Rest],
        vec![Name("p1", "c"), Name("p2", "c"), Rest],
        vec![Exchange(A, B), Rest, Called("p1", "b"), Called("p2", "a")],
    ]);
}

#[test]
fn files_both_sides_give_a_page_a_name() {
    let mut cases = vec![
        vec![Name("p1", "c"), Rename(A, D), Rest],
        vec![Rename(A, D), Name("p1", "c"), Rest],
        vec![Name("p1", "c"), Rename(A, C), Rest, Called("p1", "c")],
        vec![Name("p1", "c"), Edit(A, Op::Append, 0), Rename(A, D), Rest],
        vec![Name("p1", "a more"), Rename(A, D), Rest],
        vec![Rename(A, D), Name("p1", "a more"), Rest],
        vec![Name("p1", "a more"), Rest, Rename(A, D), Rest],
        vec![
            Name("p1", "a more"),
            Rename(A, D),
            Rest,
            Edit(D, Op::Append, 0),
            Rename(D, C),
            Rest,
        ],
        vec![Name("p1", "c"), Rename(A, D), Rest, Crash(0), Rest],
    ];
    for between in 0..=12 {
        let stop = [Go(between), Crash(0), Rest];
        cases.push([&[Name("p1", "c"), Rename(A, D)], &stop[..]].concat());
        cases.push([&[Name("p1", "c"), Rename(A, C)], &stop[..]].concat());
        cases.push([&[Name("p1", "a more"), Rename(A, D)], &stop[..]].concat());
        cases.push(vec![
            Name("p1", "a more"),
            Rename(A, D),
            Go(between),
            Hang,
            Rest,
        ]);
    }
    for between in 1..=12 {
        cases.push(vec![Name("p1", "c"), Go(between), Rename("#0", D), Rest]);
        cases.push(vec![Rename(A, D), Go(between), Name("p1", "c"), Rest]);
    }
    in_orders(cases, 2);
}

/// PATHTAKEN1987: a new file without an id goes over the file of a page, before
/// and after Holon made a page of it; the next one names a page of its own.
#[test]
fn files_a_new_file_goes_over_the_file_of_a_page() {
    let mut cases = Vec::new();
    for between in 0..=14 {
        for page in [None, Some("n1")] {
            cases.push(vec![NewFile(C, page), Go(between), Rename(C, A), Rest]);
        }
    }
    in_orders(cases, 2);
}

/// SLOTOFOTHERPAGE1987: the file of one page goes over the one of another page,
/// into which Holon writes at that moment.
#[test]
fn files_a_file_goes_over_one_that_holon_writes() {
    let mut cases = Vec::new();
    let new = || NewFile(C, Some("n1"));
    for between in 0..=12 {
        let title = [Name("n1", "c more"), Go(between)];
        for start in [vec![new(), CopyFile(A, D), Rest], vec![new(), Rest]] {
            cases.push([&start[..], &title, &[Rename(A, C), Rest]].concat());
        }
        // The write took the file off, then Holon stops.
        // Once also at each later step, up to the write of the new file.
        let later = if between == 2 { 0..=30 } else { 0..=0 };
        for after in [1, 3, 6].into_iter().chain(later) {
            let stop = [Rename(A, C), Go(after), Crash(0), Rest];
            cases.push([&[new(), Rest], &title[..], &stop].concat());
        }
        // The file goes again after the page got one: this is a deletion.
        let deleted = [Rename(A, C), Rest, DeleteFile(A), Rest];
        cases.push([&[new(), Rest], &title[..], &deleted].concat());
        // The text that comes off is of the same page.
        let edit = [Edit(C, Op::Append, 0), Rest];
        cases.push([&[new(), Rest], &title[..], &edit].concat());
    }
    in_orders(cases, 2);
}

/// SLOTUNREAD1987: the text that came off is the file of another page, and
/// nobody can read it. This page goes with a copy, also with a restart. It
/// stays when the slot can be read before the proof.
#[test]
fn files_a_file_that_nobody_can_read_comes_off_the_path_of_another_page() {
    let run = |then: &[&[Step]]| {
        let mut cases = Vec::new();
        for between in 0..=12 {
            let start = [
                NewFile(C, Some("n1")),
                Rest,
                Name("n1", "c more"),
                Go(between),
            ];
            let over = [Rename(A, C), Readable(C, false)];
            cases.extend(then.iter().map(|then| [&start[..], &over, *then].concat()));
        }
        in_orders(cases, 2)
    };
    let times = |stats: &Stats, what: &str| stats.done.get(what).copied().unwrap_or(0);
    let off = "a file that nobody can read came off";
    let went = "a page went whose text is in a slot that nobody can read";

    let goes = run(&[&[Rest], &[Rest, Crash(0), Rest], &[Go(3), Crash(0), Rest]]);
    assert!(times(&goes, went) > 0, "{:?}", goes.done);

    let stays = run(&[&[Go(2), Readable(C, true), Rest]]);
    assert!(times(&stays, off) > 0, "{:?}", stays.done);
    assert_eq!(times(&stays, went), 0);

    let read_later = run(&[&[Rest, Readable(C, true), Rest]]);
    assert!(times(&read_later, went) > 0, "{:?}", read_later.done);
    assert!(
        times(&read_later, "CAME PutBack") > 0,
        "{:?}",
        read_later.done
    );
}

/// The same, with a stop after the old record of the page ended and before its
/// new file is there.
#[test]
fn files_a_stop_before_the_new_file_of_a_page_keeps_its_hidden_value() {
    let case = |between| {
        vec![
            NewFile(C, Some("n1")),
            Rest,
            Name("n1", "c more"),
            Go(between),
            Rename(A, C),
            CrashWithoutFile("p1"),
            Rest,
            Hidden("p1"),
        ]
    };
    let stats = in_orders((0..=12).map(case), 2);
    let stops = stats.done.get("CrashWithoutFile");
    assert!(stops.is_some_and(|stops| *stops > 0), "{:?}", stats.done);
}

/// A disk without a rename that never replaces a file: after a stop between
/// the two steps the page has two files, and one of them is refused.
#[test]
fn files_a_rename_in_two_steps_loses_no_file() {
    let mut cases = vec![vec![NoSwap, Name("p1", "c"), Rest, Called("p1", "c")]];
    for between in 0..=14 {
        let start = [NoSwap, Name("p1", "c"), Go(between)];
        cases.push(
            [
                &start[..],
                &[Edit(A, Op::Append, 0), Rest, Called("p1", "c")],
            ]
            .concat(),
        );
        cases.push([&start[..], &[Crash(0), Rest]].concat());
    }
    in_orders(cases, 3);
}

/// The last part of a title names the file, and the file does not change the
/// title back.
#[test]
fn files_a_title_that_no_path_can_hold_stays() {
    all([
        vec![
            Name("p1", "x/c"),
            Rest,
            Called("p1", "x/c"),
            Edit("c.outline", Op::Append, 0),
            Rest,
            Called("p1", "x/c"),
        ],
        vec![Name("p1", "x/c"), Rest, Rename(C, "f/c.outline"), Rest],
        vec![Name("p1", "x/c"), Rest, Crash(0), Rest, Called("p1", "x/c")],
        vec![
            Name("p1", "x/c"),
            Rest,
            Name("p1", "y/c"),
            Rest,
            Called("p1", "y/c"),
        ],
    ]);
}

#[test]
fn files_the_pages_below_go_with_the_name_of_their_page() {
    let below = "a/b.outline";
    all([
        vec![
            Rename(B, below),
            Rest,
            Name("p1", "c"),
            Rest,
            Called("p1", "c"),
            Called("p2", "c/b"),
        ],
        vec![
            NoSwap,
            Rename(B, below),
            Rest,
            Name("p1", "c"),
            Rest,
            Called("p1", "c"),
            Called("p2", "c/b"),
        ],
        vec![
            Rename(B, below),
            Rest,
            Name("p1", "c"),
            Go(3),
            Edit(below, Op::Append, 0),
            Rest,
            Called("p1", "c"),
        ],
    ]);
}

#[test]
fn files_a_new_name_that_nobody_can_read_waits() {
    all([
        vec![
            Rename(A, C),
            Readable(C, false),
            Rest,
            Readable(C, true),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Readable(A, false),
            Name("p1", "c"),
            Rest,
            Readable(A, true),
            Rest,
            Called("p1", "c"),
        ],
        vec![
            Readable(B, false),
            Name("p1", "b"),
            Rest,
            Readable(B, true),
            Rest,
            Rename(B, D),
            Rest,
            Called("p1", "b"),
        ],
    ]);
}

/// The store can lose both the page and its deletion: then only the records
/// have the hidden values.
#[test]
fn files_a_new_page_goes_with_its_file_and_a_stop_loses_both() {
    let file = "a/w1/c.outline";
    let mut cases = Vec::new();
    for older in 0..4 {
        cases.push(vec![
            BELOW,
            Rest,
            DeleteFile(file),
            Rest,
            Crash(older),
            BringBack,
        ]);
        for go in [4, 8, 12, 16] {
            cases.push(vec![
                BELOW,
                Rest,
                DeleteFile(file),
                Wait(1000),
                Go(go),
                Crash(older),
                BringBack,
            ]);
        }
    }
    in_orders(cases, 3);
}

/// The page of the file at the path goes too, so no name of a page waits.
#[test]
fn files_a_file_comes_to_the_path_of_a_page_that_holon_changes() {
    let mut cases = Vec::new();
    for step in [DeletePage("p1"), Holon("p1", Op::Append, 0)] {
        let came = |go| vec![step, Go(go), Rename(B, A), Wait(1), DeletePage("p2")];
        cases.extend((0..14).map(came));
    }
    let stats = stats_of(cases, 3);
    stats.report();
    assert!(stats.compared.times(super::judge::DELETED_COPY) > 0);
}

/// Holon takes the file of the deleted page off, and it is the file of p2.
/// The judge finds the words in a told copy too, so the page has its own check.
#[test]
fn files_a_live_page_comes_to_the_path_of_a_page_that_holon_deletes() {
    let came = |go| vec![DeletePage("p1"), Go(go), Rename(B, A)];
    let mut went = Vec::new();
    for go in 0..14 {
        for org in [false, true] {
            for order in ORDERS {
                let mut files = Files::new(org, order);
                let lives = |seen: Seen| seen.store.contains_key("p2");
                if !files.run(&came(go)).is_ok_and(lives) {
                    went.push((org, order, go));
                }
            }
        }
    }
    println!(
        "p2 does not live after {} of 168 runs: {went:?}",
        went.len()
    );
    // The person moved the file to this path, and the removal leaves it free.
    let at_its_path = |go| [&came(go)[..], &[Rest, Called("p2", "a")]].concat();
    in_orders((0..14).map(at_its_path), 3);
    assert!(went.is_empty(), "the user renamed p2, and Holon deleted it");
}

/// Holon took the file of p2 off the path of a deleted page, and another file
/// comes to this path before p2 has its next one. In an order in which the path
/// is not free yet, nobody makes this file. So each order has its own end, and
/// the ends of two orders are not compared.
#[test]
fn files_another_file_takes_the_path_that_a_person_gave_a_page() {
    let mut stats = Stats::default();
    let mut ends = [0; 2];
    let times = (0..6).flat_map(|go| (0..12).map(move |later| (go, later)));
    for (n, (go, later)) in times.enumerate() {
        for org in [false, true] {
            for order in ORDERS.into_iter().cycle().skip(n).take(3) {
                let case = Case {
                    merges: true,
                    org,
                    orders: vec![order.to_vec()],
                    steps: vec![
                        DeletePage("p1"),
                        Go(go),
                        Rename(B, A),
                        Go(later),
                        NewFile(A, Some("n1")),
                        Rest,
                    ],
                };
                let times_made = |stats: &Stats| stats.done.get("NewFile").copied();
                let before = times_made(&stats);
                let seen = stats.run(&case, order).unwrap_or_else(|red| {
                    panic!("{case:?}: {}\n    {}", red.why, red.trace.join("\n    "))
                });
                let made = times_made(&stats) != before;
                let words = |lines: &Vec<Line>| {
                    let words = lines.iter().flat_map(|l| word_list(&l.text));
                    Vec::from_iter(words.map(|word| word.to_string()))
                };
                let pages = seen
                    .store
                    .iter()
                    .map(|(page, lines)| (&**page, words(lines)));
                let mut end =
                    BTreeMap::from([("p2", ["w4", "w5", "w6"].map(String::from).to_vec())]);
                if made {
                    end.insert("n1", ["w7", "w8"].map(String::from).to_vec());
                }
                assert_eq!(BTreeMap::from_iter(pages), end, "{case:?}: made {made}");
                ends[usize::from(made)] += 1;
            }
        }
    }
    println!("nobody made the file, the file has its page: {ends:?}");
    assert!(ends.iter().all(|times| *times > 0), "{ends:?}");
    stats.report();
    let told = stats.excused.get(super::judge::NAME_CANNOT_STAY);
    assert!(told.is_some_and(|told| *told > 0), "{:?}", stats.excused);
}

/// The only file with a new word comes off as the one of another page, both
/// pages were deleted, and Holon stops before or after it decided that.
#[test]
fn files_a_typed_word_comes_off_with_a_deleted_page_and_holon_stops() {
    let mut cases = Vec::new();
    for typed in [0, 4, 8, 16] {
        for stop in [2, 4, 8] {
            cases.push(vec![
                Edit(B, Op::Append, 0),
                Go(typed),
                DeletePage("p1"),
                Go(2),
                Rename(B, A),
                Wait(1),
                DeletePage("p2"),
                Go(stop),
                Crash(0),
            ]);
        }
    }
    in_orders(cases, 3);
}

/// Holon lost the record of a file, so it has no last sync that says that the
/// file had the line which a person moved into another file.
#[test]
fn files_a_line_cut_from_a_file_whose_record_is_lost_stays_out() {
    let mut cases = Vec::new();
    for paste_first in [false, true] {
        for between in [0, 1] {
            let cut = |from| {
                Carry(Carried {
                    paste_first,
                    between,
                    ..carry(from, 1, "*1", CarryWhat::CutWithAllBelow)
                })
            };
            for after in [
                vec![cut("#2"), Rest],
                vec![cut("#2"), Holon("@2", Op::Replace, 0), Rest],
                vec![CopyFile("#2", "+0"), cut("#3"), Rest],
            ] {
                let mut steps = vec![NewPageBelow("@0", "d", 4), Rest, CrashOldRecords(3)];
                steps.extend(after);
                cases.push(steps);
            }
        }
    }
    let stats = stats_of(cases, ORDERS.len());
    stats.report();
    let told = stats.excused.get(super::judge::LOST_RECORD_TOLD);
    assert!(told.is_some_and(|told| *told > 0), "{:?}", stats.excused);
}

/// A person renames a file two times. Holon saved the first new name and not
/// its title, and then its record ended: the file was away for a moment, or
/// another file came to its path.
#[test]
fn files_a_file_gets_two_names_before_holon_knows_one() {
    let mut cases = Vec::new();
    for n in 0..8 {
        for stop in [None, Some(Crash(0))] {
            let first = [Rename(A, C), Go(n)].into_iter().chain(stop);
            let first = Vec::from_iter(first);
            for go in [1, 3, 6] {
                let away = [DeleteFile(C), Go(go), BringBack, Rest, Called("p1", "c")];
                cases.push([&first[..], &away].concat());
                let edited = [DeleteFile(C), Holon("p1", Op::Append, 0)];
                cases.push([&first[..], &edited, &away[1..]].concat());
            }
            let taken = [Rename(C, D), Rename(B, C), Rest, Called("p1", "d")];
            cases.push([&first[..], &taken].concat());
        }
    }
    in_orders(cases, 3);
}

/// Holon lost the record of the file of a page. The file at the path of the page
/// keeps it, and the copy that a person made is refused. Without a file at that
/// path the other one is the renamed file.
#[test]
fn files_a_copy_beside_a_file_whose_record_is_lost_gets_no_page() {
    let lost = |after: Vec<Step>| {
        let mut steps = vec![NewPageBelow("@0", "d", 4), Rest, CrashOldRecords(3)];
        steps.extend(after);
        steps
    };
    let cut = Carry(carry("#0", 3, "*0", CarryWhat::CutWithAllBelow));
    let cases = [
        lost(vec![CopyFile("#2", "+0"), Rest]),
        lost(vec![CopyFile("#2", "+0"), cut, Rest]),
        lost(vec![Rename("#2", "+0"), Rest]),
    ];
    let mut stats = stats_of(cases, ORDERS.len());
    // The word of the copied line came two times into the store.
    let steps = vec![
        NoSwap,
        Placeholder("#2", true),
        NewPageBelow("@0", "d", 4),
        Carry(Carried {
            from: "#0",
            at: 4,
            to: "*0",
            to_at: 1,
            what: CarryWhat::CutWithAllBelow,
            paste_first: true,
            between: 1,
            typed: None,
        }),
        Holon("@0", Op::Replace, 1),
        Rest,
        SaveLate(1),
        CrashOldRecords(3),
        CopyFile("#2", "+0"),
        NewPageBelow("@0", "x/n", 3),
        Carry(Carried {
            from: "#0",
            at: 3,
            to: "*0",
            to_at: 1,
            what: CarryWhat::CutWithAllBelow,
            paste_first: false,
            between: 1,
            typed: None,
        }),
        ShiftIn(
            "#0",
            Shift {
                at: 0,
                count: 2,
                to: 1,
            },
        ),
        Placeholder("", false),
        ShiftHolon(
            "@1",
            Shift {
                at: 3,
                count: 2,
                to: 0,
            },
        ),
        Rest,
    ];
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![0, 3, 6, 0, LAST, LAST], vec![1, 1, 4]],
        steps,
    });
    stats.report();
}

/// Cases that the draw found, each with its orders of the looks.
#[test]
fn files_cases_that_the_draw_found() {
    let d = "f/d.outline";
    let g = "g/d.outline";
    let up = Shift {
        at: 6,
        count: 1,
        to: 3,
    };
    let cases: [(&[&[usize]], Vec<Step>); 31] = [
        (
            &ORDERS,
            vec![
                Holon("p1", Op::Append, 0),
                Holon("p2", Op::Append, 0),
                NewPage("c"),
                Go(2),
                Edit("#2", Op::Delete, 0),
            ],
        ),
        (
            &[&[0, 7, 4, 0, 5, 1, 6], &[2, 2, 2]],
            vec![
                Exchange(B, A),
                Placeholder(A, true),
                Placeholder("", false),
                CopyFile(B, g),
            ],
        ),
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![Holon("p2", Op::Append, 0), Go(7), Exchange(A, B), Rest],
        ),
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![
                Holon("p2", Op::Append, 0),
                Go(7),
                Exchange(A, B),
                Hang,
                Rest,
            ],
        ),
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![
                Holon("p2", Op::Append, 0),
                Go(7),
                Exchange(A, B),
                Hang,
                Rest,
                Crash(0),
                Rest,
            ],
        ),
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![
                Holon("p2", Op::Append, 0),
                Go(7),
                Exchange(A, B),
                Rest,
                DeleteFile(B),
            ],
        ),
        // The path of the page that lost its file gets free.
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![
                Holon("p2", Op::Append, 0),
                Go(7),
                Exchange(A, B),
                Rest,
                DeleteFile(A),
            ],
        ),
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![
                Holon("p2", Op::Append, 0),
                Go(7),
                Exchange(A, B),
                Go(9),
                Hang,
                Rest,
            ],
        ),
        // The text of the replaced page is in the slot of a third one.
        (
            &[&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]],
            vec![
                NewFile(C, Some("n1")),
                Rest,
                Holon("n1", Op::Append, 0),
                Go(7),
                Rename(A, C),
                Rename(B, A),
                Rest,
            ],
        ),
        (
            &[&[1, 7, LAST, 6, 2, 5, LAST], &[3, 5, 0, LAST, 5]],
            vec![ShiftIn(A, up), Hang, Rest, Exchange(B, A)],
        ),
        (
            &[&[1, 7, LAST, 6, 2, 5, LAST], &[3, 5, 0, LAST, 5]],
            vec![ShiftIn(B, up), Hang, Rest, DeleteFile(A)],
        ),
        (
            &[&[6, 2, LAST, 3], &[LAST, 3]],
            vec![
                ShiftIn(A, Shift { at: 1, ..up }),
                Edit(A, Op::Add, 5),
                CopyFile(A, C),
                Holon("p1", Op::Delete, 4),
                Rename(A, g),
                Edit(C, Op::Append, 1),
            ],
        ),
        (
            &[&[0], &[7, LAST, LAST, 4]],
            vec![
                CopyFile(A, g),
                Carry(Carried {
                    between: 9,
                    ..carry(B, 0, A, CarryWhat::CutWithAllBelow)
                }),
                DeleteFile(A),
            ],
        ),
        // Lines that Holon moved to another page come back with their old file.
        (
            &[&[4, 6, LAST], &[LAST]],
            vec![
                Rename(A, "f/e.outline"),
                Step::Move {
                    page: "p2",
                    at: 6,
                    to: "p1",
                    to_at: 3,
                },
                DeleteFile(B),
                Rest,
                BringBack,
                Rest,
            ],
        ),
        // CUTINSLOT1987
        (
            &[&[LAST, 7, 6, LAST, 3, 5], &[6]],
            vec![
                Edit(A, Op::Add, 3),
                Go(11),
                Carry(Carried {
                    from: A,
                    at: 4,
                    to: B,
                    to_at: 3,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 9,
                    typed: None,
                }),
            ],
        ),
        (
            &[&[LAST, LAST], &[2]],
            vec![
                CopyFile(A, g),
                Holon("p1", Op::Replace, 1),
                Wait(9),
                Step::Move {
                    page: "p1",
                    at: 7,
                    to: "p2",
                    to_at: 7,
                },
                Wait(1),
                DeleteFile(B),
            ],
        ),
        (
            &[&[6, LAST, 7, 7], &[5, 3, 7, 1, 6, LAST]],
            vec![
                DeletePage("p1"),
                Go(7),
                Rename(B, A),
                Wait(1),
                DeletePage("p2"),
            ],
        ),
        (
            &[&[0, 3, 6, LAST, 5, 3], &[6, LAST, 6, LAST, 3, LAST]],
            vec![Edit(A, Op::Delete, 2), Rest, Crash(1)],
        ),
        (
            &[&[LAST, 6, LAST, 6, LAST, 3, LAST], &[LAST, LAST, 0, 1, 5]],
            vec![CopyFile(B, "f/e.outline"), Rename(B, C)],
        ),
        (
            &[&[1, LAST], &[2, 0]],
            vec![NewPage("c"), Go(11), Rename(C, d), Wait(20)],
        ),
        (
            &[&[3], &[LAST, 0]],
            vec![Exchange(A, B), Holon("p1", Op::AddBelow, 5)],
        ),
        (
            &[&[LAST], &[6, 6, 2, LAST]],
            vec![Rename(A, B), Holon("p1", Op::Add, 6)],
        ),
        (
            &[&[0, 3, 6, LAST, 5, 3], &[6, LAST, 6, LAST, 3, LAST]],
            vec![
                Edit(A, Op::Delete, 2),
                Rest,
                Edit(A, Op::Append, 3),
                Crash(1),
            ],
        ),
        (
            &[&[7, 5, 0, 4, 0, 2], &[1, 7, LAST, LAST, LAST, 7, LAST]],
            vec![NewFile(g, None), Exchange(g, A)],
        ),
        (
            &[&[4, 7, 3, 6, 6, LAST, 0], &[6]],
            vec![CopyFile(A, g), Exchange(A, g)],
        ),
        (
            &[&[6, 2, 5, 2], &[6]],
            vec![Exchange(A, B), Readable(B, false), Rest, Readable(B, true)],
        ),
        (
            &[&[LAST, LAST, 3, LAST, 1], &[LAST, 3, 1, LAST, 5, 5, 6]],
            vec![
                Holon("p1", Op::Delete, 1),
                Holon("p2", Op::Replace, 0),
                DeleteFile(A),
                Go(12),
                BringBack,
                DeleteFile(B),
                BringBack,
            ],
        ),
        (
            &[&[0, 4, 5, 6, 2, 0], &[0, 5, 2, 6, 1, 5]],
            vec![
                Checkout(true),
                Go(2),
                Carry(Carried {
                    paste_first: true,
                    between: 2,
                    ..carry("m/m1.outline", 0, "m/m2.outline", CarryWhat::CutAlone)
                }),
                Edit("m/m1.outline", Op::Delete, 0),
                Go(3),
                Rename("m/m1.outline", d),
            ],
        ),
        (
            &[&[4, 4, LAST, 5], &[5, 1, 0]],
            vec![DeleteFile(B), Lose, Rest],
        ),
        (
            &[&[1, 3], &[5, 4, 7]],
            vec![Readable(A, false), NewPage("a"), Rest, Readable(A, true)],
        ),
        (
            &[&[3, LAST, 7], &[LAST, 5]],
            vec![
                Readable(A, false),
                Wait(5),
                NewFile("f/e.outline", Some("n1")),
                Readable(A, true),
                Go(10),
                Carry(Carried {
                    paste_first: true,
                    between: 7,
                    ..carry("f/e.outline", 0, A, CarryWhat::CutAlone)
                }),
                Wait(20),
            ],
        ),
    ];
    let mut stats = Stats::default();
    for (orders, steps) in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: orders.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    assert!(stats.compared.times(super::judge::BELOW_A_TYPED_WORD) > 0);
    assert!(stats.times_excused(super::judge::WAITS_FOR_THE_CALL) > 0);
    assert!(stats.times_excused(super::judge::UNDECIDED) > 0);
}

/// Another file comes over a refused copy while its job runs: the job read an
/// older text than the last look. No notice names the copy as one again.
#[test]
fn files_a_file_comes_over_a_refused_copy_while_its_job_runs() {
    let g = "g/d.outline";
    let carried = Carried {
        from: "#1",
        at: 1,
        to: "*1",
        to_at: 2,
        what: CarryWhat::CutWithAllBelow,
        paste_first: true,
        between: 1,
        typed: None,
    };
    let mut stats = Stats::default();
    for org in [false, true] {
        let mut case = |orders: &[&[usize]], steps| {
            stats.case(&Case {
                org,
                merges: true,
                orders: orders.iter().map(|order| order.to_vec()).collect(),
                steps,
            });
        };
        case(
            &[&[1, LAST, 2, 7, LAST], &[2, 7]],
            vec![
                CopyFile("#2", "+3"),
                Go(11),
                Carry(carried),
                Go(8),
                Rename("#1", "*1"),
            ],
        );
        for go in 0..24 {
            let edit = Edit(g, Op::Append, 0);
            case(
                &[ORDERS[go % ORDERS.len()]],
                vec![CopyFile(A, g), Rest, edit, Go(go), Rename(B, g)],
            );
        }
    }
    stats.report();
    assert!(stats.times_excused(super::judge::BEFORE_THE_EVENT) > 0);
}

/// The file of another page comes to the path of a page with a refused copy
/// while Holon writes there: Holon writes over it, and the copy stays refused.
#[test]
fn files_holon_writes_over_another_file_beside_a_refused_copy() {
    let g = "g/d.outline";
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in 0..12 {
            let orders: [&[usize]; 2] = [&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]];
            stats.case(&Case {
                org,
                merges: true,
                orders: orders.map(<[usize]>::to_vec).to_vec(),
                steps: vec![
                    CopyFile(B, g),
                    Rest,
                    Holon("p2", Op::Append, 0),
                    Go(go),
                    Rename(A, B),
                    Rest,
                ],
            });
        }
    }
    stats.report();
    assert!(stats.times_excused(super::judge::BESIDE_THE_WRITTEN_FILE) > 0);
}

/// A person deletes files while Holon is off: their pages go at the start, each
/// in its own kept copy, and one notice names all of them.
#[test]
fn files_a_file_goes_while_holon_is_off() {
    for org in [false, true] {
        for order in ORDERS {
            for (paths, pages) in [(vec![A], vec!["p1"]), (vec![A, B], vec!["p1", "p2"])] {
                let mut steps: Vec<_> = paths.into_iter().map(DeleteFile).collect();
                steps.push(Crash(0));
                let seen = Files::new(org, order).run(&steps).expect("the rules hold");
                let gone = |n: &Notice| match &n.what {
                    What::GoneAtStart { copies } => Some(copies.len()),
                    _ => None,
                };
                let told: Vec<_> = seen.notices.iter().map(gone).collect();
                assert_eq!(told, [Some(pages.len())], "{:?}", seen.notices);
                assert_eq!(seen.kept.len(), pages.len());
                for page in pages {
                    assert!(!seen.store.contains_key(page), "{page} stands");
                    let copies = seen.kept.values().filter(|text| text.contains(page));
                    assert_eq!(copies.count(), 1, "{page}: {:?}", seen.kept);
                }
            }
        }
    }
}

/// The file of a page that went at a start is there again: the page lives, so
/// only its kept copy is told.
#[test]
fn files_a_file_comes_back_after_its_page_went_at_a_start() {
    for org in [false, true] {
        for order in ORDERS {
            let steps = [DeleteFile(A), Crash(0), Rest, BringBack, Rest];
            let seen = Files::new(org, order).run(&steps).expect("the rules hold");
            assert!(seen.store.contains_key("p1"), "p1 is gone");
            let whats: Vec<_> = seen.notices.iter().map(|n| &n.what).collect();
            let gone = |w: &&What| matches!(w, What::GoneAtStart { .. });
            assert!(!whats.iter().any(gone), "{whats:?}");
            let copies = whats.iter().filter(|w| matches!(w, What::KeptCopy { .. }));
            assert_eq!((copies.count(), seen.kept.len()), (1, 1), "{whats:?}");
        }
    }
}

/// A page goes at a start while the copy of another page stands since an
/// earlier start: the notice of that copy stands all the time, also when a
/// listing ends while the job that lets the page go runs.
#[test]
fn files_the_notice_of_an_old_copy_comes_once_in_a_start() {
    for org in [false, true] {
        for (order, listed_again) in ORDERS.iter().flat_map(|o| [(*o, false), (*o, true)]) {
            let mut files = Files::new(org, order);
            files
                .run(&[DeleteFile(A), Crash(0), Rest])
                .expect("the rules hold");
            let came = |files: &Files| files.done.get("CAME KeptCopy").copied().unwrap_or(0);
            let before = came(&files);
            files.step(DeleteFile(B));
            files.step(Crash(0));
            if listed_again {
                files.list_before_the_keep_ends();
            }
            let seen = files.rest().expect("the rules hold");
            assert_eq!(seen.kept.len(), 2, "{order:?}, {listed_again}");
            assert_eq!(came(&files) - before, 1, "{order:?}, {listed_again}");
        }
    }
}

/// The value of a line of a deleted page is only in a row of the records. The
/// loss of a saved row is the only excuse: without a loss the value is back,
/// and a row that Holon never wrote excuses nothing.
#[test]
fn files_only_a_lost_row_excuses_a_hidden_value_of_a_deleted_page() {
    for (last, written, excused) in [
        (Crash(0), true, false),
        (CrashOldRecords(3), true, true),
        (CrashOldRecords(3), false, false),
    ] {
        let mut files = Files::new(false, &[0]);
        files.run(&[DeleteFile(A)]).expect("the rules hold");
        assert!(files.hidden_rows().contains_key("l1"), "no row of l1");
        if !written {
            files.records.disk.hidden.clear();
        }
        files.step(BringBack);
        files.step(last);
        let end = files.rest();
        let form = format!("{last:?}, written {written}");
        match written {
            true => assert_eq!(end.unwrap().hidden.contains_key("l1"), !excused, "{form}"),
            false => assert!(
                end.unwrap_err().iter().any(|(rule, _)| *rule == 5),
                "{form}"
            ),
        }
        let counted = files.excused.get(super::HIDDEN_LOST_WITH_RECORDS);
        assert_eq!(counted.is_some_and(|n| *n > 0), excused, "{form}");
    }
}

/// RECORDBACK1987: the last commits of the records are gone at a start, and
/// the files and the store stay.
#[test]
fn files_the_records_go_back() {
    let made = || vec![NewPage("c"), Rest];
    let read = || vec![NewFile(C, None), Rest];
    let then = |mut first: Vec<Step>, more: Vec<Step>| {
        first.extend(more);
        first
    };
    let before = [
        vec![],
        vec![Edit(A, Op::Append, 0), Rest],
        vec![Holon("p1", Op::Append, 0), Rest],
        made(),
        read(),
        // Both sides change, and the file has no record.
        then(
            made(),
            vec![Holon("p3", Op::Append, 0), Edit(C, Op::Add, 0)],
        ),
        then(made(), vec![Edit(C, Op::Append, 0), Edit(A, Op::Append, 0)]),
        then(
            read(),
            vec![Edit(C, Op::Append, 0), Holon("p1", Op::Append, 0)],
        ),
        then(made(), vec![DeleteFile(C)]),
        then(read(), vec![DeleteFile(C)]),
        then(made(), vec![Rename(C, D)]),
        then(made(), vec![Name("p3", "d")]),
        then(made(), vec![Rename(C, D), Name("p3", "e")]),
        then(made(), vec![DeletePage("p3")]),
        then(made(), vec![DeletePage("p3"), Rest]),
        vec![DeletePage("p1"), Rest],
        vec![DeleteFile(A), Rest],
        vec![DeleteFile(A), Rest, BringBack],
        vec![DeleteFile(A), Rest, BringBack, Rest],
        vec![Rename(A, C), Rest],
        vec![Rename(A, C), Rest, Holon("p1", Op::Append, 0)],
        vec![Name("p1", "d"), Rest],
        vec![Exchange(A, B), Rest],
        vec![Carry(carry(A, 0, B, CarryWhat::CutWithAllBelow)), Rest],
        vec![CopyFile(A, C), Rest],
    ];
    let mut cases = Vec::new();
    for steps in before {
        for commits in 1..=MOST_LOST {
            cases.push(then(steps.clone(), vec![CrashOldRecords(commits)]));
        }
    }
    in_orders(cases, 2);
}

/// OLDFILEBACK1987: a file that goes and comes back before Holon looks changes
/// nothing of what Holon and the person did to its lines.
#[test]
fn files_a_file_that_is_back_ends_as_one_that_never_went() {
    for (steps, l1, l2) in [
        (vec![Holon("p1", Op::Delete, 0)], false, false),
        (vec![Holon("p1", Op::Replace, 1)], true, true),
        (
            vec![Edit(A, Op::Append, 1), Holon("p1", Op::Replace, 1)],
            true,
            true,
        ),
        (
            vec![Edit(A, Op::Append, 0), Holon("p1", Op::Delete, 0)],
            true,
            false,
        ),
    ] {
        for org in [false, true] {
            for order in ORDERS {
                let end = |more: &[Step]| {
                    let mut files = Files::new(org, order);
                    let seen = files.run(&[&steps[..], more].concat());
                    seen.expect("no rule breaks").store["p1"].clone()
                };
                let stayed = end(&[]);
                let has = |id: &str| stayed.iter().any(|l| l.id.as_deref() == Some(id));
                let form = format!("{steps:?} {org} {order:?}");
                assert_eq!((has("l1"), has("l2")), (l1, l2), "{form}");
                assert_eq!(end(&[DeleteFile(A), BringBack]), stayed, "{form}");
            }
        }
    }
}

/// BACKBESIDEMOVED1987: Holon moves a line to another page, and the file of its
/// old page goes for a rest and comes back.
#[test]
fn files_a_file_comes_back_with_a_line_that_holon_moved_away() {
    let mut cases = Vec::new();
    for at in [0, 2] {
        let moved = Move {
            page: "p1",
            at,
            to: "p2",
            to_at: 2,
        };
        for edit in [None, Some(Edit(A, Op::Add, 1)), Some(Edit(A, Op::Append, at))] {
            let before = Vec::from_iter([moved].into_iter().chain(edit).chain([DeleteFile(A)]));
            for between in [
                vec![Rest],
                vec![Rest, Crash(0), Rest],
                vec![Rest, Holon("p2", Op::Append, 3), Rest],
            ] {
                for back in [vec![BringBack], vec![BringBack, Rename(A, D)]] {
                    cases.push([&before[..], &between, &back].concat());
                }
            }
        }
    }
    let mut stats = Stats::default();
    for steps in cases {
        for (org, merges) in [(false, true), (false, false), (true, true), (true, false)] {
            stats.case(&Case {
                org,
                merges,
                orders: ORDERS.map(<[usize]>::to_vec).to_vec(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
}

/// The limit of BACKBESIDEMOVED1987: after a day the line that comes back is a
/// copy of its own. Not drawn: no drawn step lets a day go by.
#[test]
fn files_a_line_that_holon_moved_away_is_a_copy_when_its_file_comes_back_after_two_days() {
    const TWO_DAYS_MS: i64 = 2 * 24 * 60 * 60 * 1000;
    for org in [false, true] {
        for (later, wanted) in [(0, vec!["p2"]), (TWO_DAYS_MS, vec!["p1", "p2"])] {
            let mut files = Files::new(org, &[0]);
            files.start();
            files.rest().expect("the two sides meet");
            files.step(Move {
                page: "p1",
                at: 0,
                to: "p2",
                to_at: 2,
            });
            files.step(DeleteFile(A));
            files.pass(REST);
            assert!(!files.store_view().contains_key("p1"), "org {org}");
            files.now.wall = WallTime(files.now.wall.0 + later);
            files.pass(REST);
            files.step(BringBack);
            files.pass(REST);
            files.pass(REST);
            let trace = files.trace.join("\n");
            for view in [files.store_view(), files.files_view()] {
                let has = |lines: &Vec<Line>| lines.iter().any(|l| l.text == "w1");
                let on = view.iter().filter(|(_, lines)| has(lines));
                let on = Vec::from_iter(on.map(|(page, _)| page.as_str()));
                assert_eq!(on, wanted, "org {org}, {later} ms later\n{trace}");
            }
        }
    }
}

/// Two pages change their names while a copy of one of them stands below a
/// third name.
#[test]
fn files_two_names_change_while_a_copy_stands() {
    let mut stats = Stats::default();
    for org in [false, true] {
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![LAST, 5, 4, 5, 1, 5, 7], vec![4, 3, LAST, 5]],
            steps: vec![
                Rename("#1", "+1"),
                CopyFile("#2", "+3"),
                Wait(18),
                Exchange("#2", "*1"),
            ],
        });
    }
    stats.report();
}

/// Another page comes to a path between the look and the job of the file there.
#[test]
fn files_another_page_comes_between_the_look_and_the_job() {
    let edit = |n| {
        vec![
            Edit(B, Op::Append, 1),
            Go(n),
            Holon("p1", Op::Append, 1),
            Exchange(A, B),
        ]
    };
    in_orders((0..14).map(edit), 3);
}

/// New files without an id, one after the other at the same path: each one is
/// a page of its own, also when Holon stops while it takes one in.
#[test]
fn files_a_new_file_at_the_path_of_a_renamed_one() {
    let stops = [None, Some(0), Some(4), Some(8), Some(12)];
    all(stops.map(|stop| {
        let mut steps = vec![NewFile(C, None), Rest, Rename(C, D), Rest];
        steps.push(NewFile(C, None));
        steps.extend(stop.into_iter().flat_map(|go| [Go(go), Crash(1)]));
        steps.extend([Rest, Rename(C, "e.outline"), Rest]);
        steps.extend([NewFile(C, None), Rest, Holon("p1", Op::Append, 0)]);
        steps
    }));
}

/// A person deletes a line, and the page of the file goes to another path
/// before, while or after Holon takes the deletion in.
#[test]
fn files_a_line_goes_and_its_page_gets_another_path() {
    let delete = |file| Edit(file, Op::Delete, 1);
    let mut cases = Vec::new();
    for n in 0..16 {
        cases.push(vec![delete(B), Go(n), Exchange(A, B)]);
        cases.push(vec![delete(B), Go(n), Rename(B, C), Rename(A, B)]);
        cases.push(vec![Exchange(A, B), Go(n), delete(A)]);
        cases.push(vec![delete(B), Go(n), Exchange(A, B), Go(4), Crash(0)]);
    }
    in_orders(cases, 3);
}

/// A new file without an id comes at the path of a renamed file, before Holon
/// saw the rename.
#[test]
fn files_a_new_file_comes_beside_the_rename_of_the_old_one() {
    let mut cases = Vec::new();
    for n in 0..8 {
        let steps = vec![Rename(A, C), Go(n), NewFile(A, None)];
        let and = |step| Vec::from_iter(steps.iter().copied().chain([step]));
        cases.extend([
            and(Lose),
            and(Holon("p1", Op::Append, 0)),
            and(Edit(C, Op::Append, 1)),
            and(Crash(0)),
            steps.clone(),
        ]);
    }
    in_orders(cases, 3);
}

/// The same between the read and the exchange of a write: the new text comes
/// into a slot of the page.
#[test]
fn files_a_new_file_comes_beside_the_rename_while_holon_writes() {
    let mut cases = Vec::new();
    for n in 0..20 {
        let steps = vec![
            Holon("p1", Op::Append, 0),
            Go(n),
            Rename(A, C),
            NewFile(A, None),
        ];
        cases.push([&steps[..], &[Go(n % 5), Crash(0)]].concat());
        cases.push(steps);
    }
    in_orders(cases, 3);
}

/// Two files change their names, and Holon deletes one of the pages before a
/// look at its new file.
#[test]
fn files_two_names_change_and_holon_deletes_a_page() {
    let edit = Edit(B, Op::Append, 0);
    let cut = Carry(carry(B, 0, A, CarryWhat::CutWithAllBelow));
    let swap = Exchange(A, B);
    all([
        vec![swap, DeletePage("p1")],
        vec![DeletePage("p1"), swap],
        vec![swap, edit, DeletePage("p1")],
        vec![swap, DeletePage("p1"), edit],
        vec![swap, DeletePage("p1"), Crash(0)],
        vec![swap, cut, Holon("p1", Op::Append, 6), DeletePage("p1")],
    ]);
    let mut stats = Stats::default();
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![7, LAST, 3], vec![LAST, 4]],
        steps: vec![
            Exchange("#2", "*1"),
            Carry(Carried {
                to_at: 4,
                ..carry("#1", 0, "*0", CarryWhat::CutWithAllBelow)
            }),
            Holon("@2", Op::Append, 6),
            DeletePage("@2"),
        ],
    });
    stats.report();
}

/// The mark of a new file is saved, but the save ends with a failure. When the
/// file goes before its page lands, neither a page nor a record is left.
/// Fixed: the draw of the files has no failed calls.
#[test]
fn files_a_new_file_whose_mark_failed_goes_before_its_page_lands() {
    let marked = Fails(Kind::SaveRecords, Fault::After);
    let not_landed = Fails(Kind::Apply, Fault::Before);
    for before in [
        vec![marked],
        vec![marked, not_landed],
        vec![marked, Crash(0)],
        vec![marked, not_landed, Crash(0)],
    ] {
        for goes in [true, false] {
            for org in [false, true] {
                for order in ORDERS {
                    let mut steps = vec![NewFile(C, None)];
                    steps.extend(&before);
                    steps.extend(goes.then_some(DeleteFile(C)));
                    let form = format!("{steps:?} {org} {order:?}");
                    let mut files = Files::new(org, order);
                    let seen = (files.run(&steps))
                        .unwrap_or_else(|e| panic!("{form}: {e:?}\n{}", files.trace.join("\n")));
                    let trace = files.trace.join("\n");
                    let idle = files.done.keys().find(|name| name.ends_with("did nothing"));
                    assert_eq!(idle, None, "{form}\n{trace}");
                    let told = files.done.contains_key("CAME WriteWaits");
                    assert!(told, "{form}: no notice of the failure\n{trace}");
                    let records = files.records.disk.files.iter();
                    let records: Vec<_> = records.map(|r| r.file.as_str()).collect();
                    let there = 2 + usize::from(!goes);
                    assert_eq!(records.len(), there, "{form}: {records:?}\n{trace}");
                    assert_eq!(seen.store.len(), there, "{form}\n{trace}");
                    assert!(files.waits.is_empty(), "{form}: {:?}\n{trace}", files.waits);
                }
            }
        }
    }
}

/// A copy of the file of a page, and then a new text without an id at the path
/// of this file. The copy has the page, but not when Holon refused it before
/// and saw no moment without the file: then the text lost its id.
#[test]
fn files_a_new_text_without_an_id_comes_beside_a_copy() {
    let (copy, new) = (CopyFile(A, C), NewFile(A, None));
    let with_restarts = |looks: [&[Step]; 2], end: &[Step]| {
        let [copied, gone] = looks;
        let steps = |stop: [bool; 3]| {
            let off = |n: usize| stop[n].then_some(Crash(0));
            let mut steps = vec![copy];
            steps.extend(copied.iter().copied().chain(off(0)));
            steps.push(DeleteFile(A));
            steps.extend(gone.iter().copied().chain(off(1)));
            steps.extend(end.iter().copied().chain([new]).chain(off(2)));
            steps
        };
        let none = [false; 3];
        [
            steps(none),
            steps([true, false, false]),
            steps([false, true, false]),
            steps([false, false, true]),
        ]
    };
    let edit = Edit(C, Op::Append, 1);
    let mut not_seen = Vec::new();
    let mut refused = Vec::new();
    let mut gone = Vec::new();
    for end in [&[][..], &[edit]] {
        not_seen.extend(with_restarts([&[], &[]], end));
        refused.extend(with_restarts([&[Rest], &[]], end));
        gone.extend(with_restarts([&[Rest], &[Rest]], end));
        gone.extend(with_restarts([&[], &[Rest]], end));
    }
    let times = |cases: Vec<Vec<Step>>, orders| {
        let stats = stats_of(cases, orders);
        stats.report();
        stats.times_excused(super::LOST_ITS_ID)
    };
    let runs = |cases: &Vec<Vec<Step>>| (2 * ORDERS.len() * cases.len()) as u64;
    let all_refused = runs(&refused);
    assert_eq!(times(not_seen, ORDERS.len()), 0, "Holon never saw the copy");
    assert_eq!(times(refused, ORDERS.len()), all_refused, "it saw the copy");
    assert_eq!(times(gone, ORDERS.len()), 0, "it saw that the file went");

    // The look at the missing file comes or not, so no two orders are alike.
    let between = (0..24).map(|n| vec![copy, Rest, DeleteFile(A), Go(n), new]);
    let between = Vec::from_iter(between);
    let all = 2 * between.len() as u64;
    let times = times(between, 1);
    assert!(
        0 < times && times < all,
        "{times} of {all} texts lost the id"
    );
}

/// Prints how often the excuse was used, also when a case is red.
fn times(what: &str, cases: Vec<Vec<Step>>, orders: usize) -> u64 {
    let stats = stats_of(cases, orders);
    let times = stats.times_excused(what);
    println!("COUNT {what}: {times} of {} runs", stats.runs);
    stats.report();
    times
}

/// The file of a page goes over the copy that Holon refused, and a new text
/// comes to its path: on the disk this is a text that lost its id beside the
/// copy, but not when Holon saw the empty path.
#[test]
fn files_a_new_text_comes_behind_a_file_that_went_over_its_refused_copy() {
    let (copy, over, new) = (CopyFile(A, C), Rename(A, C), NewFile(A, None));
    let mut unseen = Vec::new();
    for before in [&[][..], &[Edit(A, Op::Append, 0)]] {
        for after in [&[][..], &[Edit(C, Op::Append, 1)]] {
            for stop in 0..4 {
                let off = |n: usize| Vec::from_iter((stop == n).then_some(Crash(0)));
                let mut steps = vec![copy, Rest];
                steps.extend(off(1).into_iter().chain(before.iter().copied()));
                steps.push(over);
                steps.extend(
                    after
                        .iter()
                        .copied()
                        .chain(off(2))
                        .chain([new])
                        .chain(off(3)),
                );
                unseen.push(steps);
            }
        }
    }
    let all = 2 * 3 * unseen.len() as u64;
    let stats = stats_of(unseen, 3);
    let refused = stats.times_excused(super::judge::BESIDE_A_LOST_ID);
    println!("COUNT {}: {refused}", super::judge::BESIDE_A_LOST_ID);
    stats.report();
    assert_eq!(stats.times_excused(super::LOST_ITS_ID), all);
    assert!(refused > 0, "a start tells the copy again");
    let others = vec![vec![copy, Rest, over, Rest, new], vec![copy, over, new]];
    assert_eq!(times(super::LOST_ITS_ID, others, 3), 0);
}

/// The new text comes while the job of the copy runs: it is the file of the
/// page or a new page.
#[test]
fn files_a_new_text_comes_before_the_end_of_the_job_of_the_copy() {
    let mut cases = Vec::new();
    for go in 0..24 {
        for leaves in [DeleteFile(A), Rename(A, C)] {
            cases.push(vec![CopyFile(A, C), Go(go), leaves, NewFile(A, None)]);
        }
    }
    let all = 2 * cases.len() as u64;
    let stats = stats_of(cases, 1);
    let [open, page, new] = [
        super::BEFORE_THE_END,
        super::THEN_ITS_PAGE,
        super::THEN_A_NEW_ONE,
    ]
    .map(|what| stats.times_excused(what));
    println!("COUNT {}: {open} of {all} runs", super::BEFORE_THE_END);
    println!("COUNT of these: {page} the page, {new} a new page");
    stats.report();
    assert!(0 < open && open < all, "{open} of {all}");
    assert_eq!(page + new, open, "each has one of the two ends");
}

/// A look finds the empty path, and Holon stops before the page has its new
/// file: the next start does not know of this look.
#[test]
fn files_a_new_text_comes_after_a_stop_that_forgot_the_empty_path() {
    let steps = |go| {
        let (copy, new) = (CopyFile(A, C), NewFile(A, None));
        vec![copy, Rest, DeleteFile(A), Go(go), Crash(0), new]
    };
    let cases = Vec::from_iter((0..36).map(steps));
    let all = 2 * cases.len() as u64;
    let lost = times(super::LOST_ITS_ID, cases, 1);
    assert!(0 < lost && lost < all, "{lost} of {all}");
}

/// A program saves its old text of a file without a line, after Holon wrote the
/// file, while the names of the files change. Each line stays.
#[test]
fn files_a_late_save_lacks_a_line() {
    let changes = [
        None,
        Some(Rename(A, C)),
        Some(CopyFile(A, C)),
        Some(Exchange(A, B)),
    ];
    let mut cases = Vec::new();
    for change in changes {
        for wait in [Rest, Go(30)] {
            for save_first in [true, false] {
                let mut steps = vec![Holon("p1", Op::Replace, 0), wait];
                steps.extend(change);
                steps.insert(if save_first { 2 } else { steps.len() }, SaveLate(2));
                cases.push(steps);
            }
        }
    }
    // The same line that Holon typed over, also one without an id in the slot.
    cases.push(vec![
        Holon("p1", Op::Replace, 0),
        Rest,
        Holon("p1", Op::Replace, 1),
        SaveLate(1),
    ]);
    cases.push(vec![
        NewFile(C, Some("n1")),
        Rest,
        Holon("n1", Op::Replace, 1),
        SaveLate(1),
    ]);
    in_orders(cases, 2);
}

/// The removal of a slot hangs, and its page gets another file that shows the
/// old text of the slot. The removal ends at each point of the take-in of that
/// file, and then Holon stops at some point, or not.
#[test]
fn files_a_removal_of_a_slot_hangs_while_its_page_gets_another_file() {
    let mut done: BTreeMap<String, u64> = BTreeMap::new();
    let mut reds = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for (go, stop) in
                (0..=14).flat_map(|go| [None, Some(0), Some(2), Some(5)].map(|s| (go, s)))
            {
                let form = format!("{org} {order:?} {go} {stop:?}");
                let mut files = Files::new(org, order);
                files
                    .run(&[Holon("p1", Op::Replace, 0)])
                    .expect("the rules hold");
                // 10 s is the limit of a removal.
                for step in [
                    HoldRemoval,
                    Wait(11_000),
                    Rename(A, C),
                    OldText(C),
                    Go(go),
                    RemovalEnds,
                ] {
                    files.step(step);
                }
                if let Some(calls) = stop {
                    files.step(Go(calls));
                    files.step(Crash(0));
                }
                let end = files.rest();
                let rows = &files.records.disk.slots;
                let again = files.done.contains_key(super::SLOT_AGAIN);
                if !end.as_ref().is_ok_and(|seen| seen.notices.is_empty())
                    || !rows.is_empty()
                    || !files.waits.is_empty()
                {
                    let notices = end.map(|seen| seen.notices);
                    let red = format!(
                        "{form}, a row again {again}: {notices:?}, rows {rows:?}, waits {:?}",
                        files.waits
                    );
                    reds.push((red, files.trace.join("\n")));
                }
                for (what, n) in &files.done {
                    *done.entry(what.clone()).or_default() += n;
                }
            }
        }
    }
    println!("done: {done:?}");
    none_red(&reds);
    assert!(
        !done.keys().any(|what| what.ends_with("did nothing")),
        "{done:?}"
    );
    assert!(
        !done.contains_key(super::SLOT_AGAIN),
        "the row of a removed slot was saved again: {done:?}"
    );
}

/// The first line of each red case, and the steps of the first one.
fn none_red(reds: &[(String, String)]) {
    for (red, _) in reds {
        println!("RED {red}");
    }
    let first = reds.first().map(|(_, trace)| trace);
    assert!(
        reds.is_empty(),
        "{} red cases, the first:\n{}",
        reds.len(),
        first.unwrap()
    );
}

/// A page that Holon deletes long after a start did not go at the start, also
/// when a person changes its file at any moment of the removal, and a save of
/// the records fails.
#[test]
fn files_a_page_that_goes_later_is_not_told_as_gone_at_the_start() {
    let (mut copies, mut lives) = (0, 0);
    let mut reds = Vec::new();
    for org in [false, true] {
        for order in [ORDERS[0], ORDERS[1]] {
            for (go, fails) in (0..24).flat_map(|go| [(go, false), (go, true)]) {
                let mut files = Files::new(org, order);
                files.run(&[Crash(0), Rest]).expect("the rules hold");
                for step in [DeletePage("p1"), Go(go), Edit(A, Op::Append, 0)] {
                    files.step(step);
                }
                if fails {
                    files.step(Fails(Kind::SaveRecords, Fault::Before));
                }
                files.step(Lose);
                let form = format!("{org} {order:?} {go} {fails}");
                let end = files.rest();
                let trace = files.trace.join("\n");
                let seen = match end {
                    Ok(seen) => seen,
                    Err(red) => {
                        reds.push((format!("{form}: {red:?}"), trace));
                        continue;
                    }
                };
                copies += seen.kept.len();
                lives += usize::from(seen.store.contains_key("p1"));
                if files.done.contains_key("CAME GoneAtStart") {
                    reds.push((format!("{form}: told as gone at the start"), trace));
                }
            }
        }
    }
    println!("done: kept copies {copies}, the page lives {lives}");
    none_red(&reds);
    assert!(lives > 0, "no save brought the page back");
}

/// One side takes all words of the first line while the other one changes it:
/// the words of the other side stand whole, or a kept copy tells the two texts.
#[test]
fn files_one_side_takes_all_words_of_a_line() {
    let mut cases = Vec::new();
    for (file, holon) in [
        (Op::CutWords, Op::Append),
        (Op::CutWords, Op::Replace),
        (Op::Append, Op::CutWords),
        (Op::Replace, Op::CutWords),
        (Op::CutWords, Op::CutWords),
    ] {
        for go in 0..=12 {
            let (file, holon) = (Edit(A, file, 0), Holon("p1", holon, 0));
            cases.push(vec![file, Go(go), holon]);
            cases.push(vec![holon, Go(go), file]);
        }
    }
    let stats = in_orders(cases, 1);
    for end in cut_words::ENDS.into_iter().chain([judge::WORDS_KEPT]) {
        assert!(stats.times_excused(end) > 0, "never came: {end}");
    }
}

/// The placeholder at the path of a page is the file of another page: neither
/// page is gone before its text was read.
#[test]
fn files_a_placeholder_comes_to_the_path_of_another_page() {
    let renamed = [Placeholder(A, true), Rename(A, B)];
    let back = [
        Rest,
        Hidden("p1"),
        Placeholder("", false),
        Rest,
        Hidden("p1"),
    ];
    all([
        [&renamed[..], &back].concat(),
        [&renamed[..], &[Lose], &back].concat(),
    ]);
}

/// The first write of a page hangs, and a person puts the file of another page
/// at its path.
#[test]
fn files_the_file_of_another_page_goes_over_a_first_write_that_hangs() {
    // The first write is the call that hangs, after it made the file.
    let hangs = [NewPage("c"), Go(11), Hang];
    let come: [&[Step]; 3] = [
        &[Rename(B, C)],
        &[Edit(B, Op::Append, 1), Rename(B, C)],
        &[Rename(B, C), Edit(C, Op::Delete, 1)],
    ];
    let mut never = Vec::new();
    let mut ends = Vec::new();
    for come in come {
        for edit in [&[][..], &[Holon("p3", Op::Append, 0)]] {
            let case =
                |rest: &[Step]| [&hangs[..], come, edit, rest, &[Rest, Hidden("p2")]].concat();
            never.push(case(&[]));
            for good in [true, false] {
                ends.push(case(&[HangEnds(good)]));
                ends.push(case(&[Rest, HangEnds(good)]));
            }
            ends.push(case(&[Crash(0)]));
            ends.push(case(&[Rest, Crash(0)]));
        }
    }
    let runs = 2 * ORDERS.len() * never.len();
    let stats = in_orders(never, ORDERS.len());
    // The page is told as replaced before the write ends.
    let told = stats.done.get("END notice NoFile(Replaced");
    assert_eq!(told, Some(&(runs as u64)));
    all(ends);
}

/// Each call of the first write of a page hangs, and the notice stands after
/// the next listing too.
#[test]
fn files_a_first_write_hangs_at_each_call() {
    let hangs = |calls| [NewPage("c"), Go(calls), Hang, Rest];
    let stats = in_orders(
        (0..=11).flat_map(|calls| {
            let hangs = hangs(calls);
            [
                hangs.to_vec(),
                [&hangs[..], &[Rename(B, C)]].concat(),
                [&hangs[..3], &[Rename(B, C)]].concat(),
            ]
        }),
        2,
    );
    assert!(stats.times_excused(super::judge::FIRST_WRITE_HANGS) > 0);
}

/// Found by the draw: Holon deletes a page, and its lines with hidden values
/// come into another file, or its file has a copy.
fn a_line_of_a_deleted_page_goes_on_in_another_file(n: usize) {
    let carry = |from, at, to, to_at, what, paste_first, between| {
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what,
            paste_first,
            between,
            typed: None,
        })
    };
    let shift = |at, count, to| Shift { at, count, to };
    let cut = CarryWhat::CutAlone;
    let moves = |page, at, to, to_at| Move {
        page,
        at,
        to,
        to_at,
    };
    let cases: [(bool, [&[usize]; 2], Vec<Step>); 2] = [
        (
            true,
            [&[5, 99, 99, 0, 1, 99, 99], &[2, 0, 99, 99]],
            vec![
                moves("@0", 0, "@2", 5),
                Holon("@1", Op::Append, 7),
                Edit("#1", Op::AddBelow, 5),
                Rest,
                DeletePage("@0"),
                carry("#0", 3, "*0", 1, cut, false, 0),
                Edit("#0", Op::Add, 3),
            ],
        ),
        (
            false,
            [&[2], &[99, 99, 2]],
            vec![
                Holon("@0", Op::AddBelow, 3),
                NewPage("c more"),
                DeletePage("@1"),
                Hang,
                ShiftHolon("@1", shift(7, 3, 2)),
                Edit("#1", Op::Add, 3),
                carry("#1", 7, "*0", 2, cut, true, 0),
                NewFile("+3", None),
                ShiftHolon("@0", shift(1, 2, 0)),
                CopyFile("#1", "+3"),
                Rest,
            ],
        ),
    ];
    let (org, orders, steps) = cases.into_iter().nth(n).expect("one of the two");
    let mut stats = Stats::default();
    stats.case(&Case {
        org,
        merges: true,
        orders: orders.map(<[usize]>::to_vec).to_vec(),
        steps,
    });
    stats.report();
}

#[test]
fn files_a_line_cut_from_the_file_of_a_deleted_page_has_its_hidden_value() {
    a_line_of_a_deleted_page_goes_on_in_another_file(0);
}

#[test]
fn files_a_line_cut_from_a_deleted_page_beside_a_copy_has_its_hidden_value() {
    a_line_of_a_deleted_page_goes_on_in_another_file(1);
}

fn lines_go_to_and_from_a_deleted_page(more: bool) {
    let (cut, copy) = (CarryWhat::CutWithAllBelow, CarryWhat::Copy);
    let carry = |from, at, to, to_at, what, between| {
        Carry(Carried {
            to_at,
            between,
            ..carry(from, at, to, what)
        })
    };
    let mut steps = vec![
        Move {
            page: "@1",
            at: 1,
            to: "@0",
            to_at: 3,
        },
        DeletePage("@0"),
        carry("#0", 3, "*0", 11, cut, 11),
        carry("#1", 1, "*1", 4, copy, 0),
    ];
    if more {
        let shift = Shift {
            at: 4,
            count: 1,
            to: 2,
        };
        let below = NewPageBelow("@0", "c", 3);
        steps.splice(2..2, [ShiftHolon("@0", shift), below]);
        steps.insert(1, Edit("#2", Op::Add, 5));
        steps.insert(0, NoSwap);
        steps.push(Rest);
    }
    let mut stats = Stats::default();
    stats.case(&Case {
        org: false,
        merges: false,
        orders: vec![vec![LAST, 1, 7, 5, 6, LAST], vec![7]],
        steps,
    });
    stats.report();
}

/// The take-in that makes the page again has ended, and its save not yet.
#[test]
fn files_a_line_comes_into_another_file_beside_the_save_of_its_page_that_lives() {
    lines_go_to_and_from_a_deleted_page(false);
}

#[test]
fn files_a_copy_of_a_line_that_went_with_the_other_page_stays() {
    lines_go_to_and_from_a_deleted_page(true);
}

/// A pasted line waits for the cut of its original, and its file changes the
/// name with another one meanwhile. The line stays in the file, also when the
/// person deletes the original only then.
#[test]
fn files_two_files_change_names_while_a_pasted_line_waits() {
    let mut cases = Vec::new();
    for go in [0, 3, 7, 12, 20] {
        let paste = Carry(Carried {
            to_at: 1,
            ..carry(A, 2, B, CarryWhat::Copy)
        });
        let names = [paste, Go(go), Exchange(A, B)];
        cases.push([&names[..], &[Rest]].concat());
        // The original is in the file with the other name now.
        for more in [0, 9, 25] {
            cases.push([&names[..], &[Go(more), Edit(B, Op::Delete, 2)]].concat());
        }
    }
    in_orders(cases, 3);
    // The cut of the line is in a text that a write of Holon took off.
    let mut stats = Stats::default();
    let cut = |between| {
        Carry(Carried {
            to_at: 3,
            between,
            ..carry("#2", 4, "*1", CarryWhat::CutWithAllBelow)
        })
    };
    let shift = Shift {
        at: 0,
        count: 1,
        to: 3,
    };
    let last = Carry(Carried {
        to_at: 3,
        between: 4,
        ..carry("#2", 0, "*0", CarryWhat::CutAlone)
    });
    for (orders, steps) in [
        (
            vec![vec![6]],
            vec![
                NewFile("+2", None),
                Rest,
                Edit("#2", Op::Add, 3),
                Go(10),
                cut(8),
                Go(7),
                Exchange("#0", "*0"),
            ],
        ),
        (
            vec![vec![LAST, 7, 6, LAST, 3, 5], vec![6]],
            vec![
                Edit("#2", Op::Add, 3),
                NewFile("+2", None),
                Go(2),
                ShiftIn("#2", shift),
                Wait(5),
                Edit("#2", Op::Add, 3),
                Go(11),
                cut(9),
                Go(9),
                Exchange("#0", "*0"),
                Go(2),
                last,
                Go(2),
                Rest,
            ],
        ),
    ] {
        stats.case(&Case {
            org: true,
            merges: true,
            orders,
            steps,
        });
    }
    stats.report();
}

/// The path of page p1 is free after a rename. Holon makes a page with the name
/// of this path while a person makes a file there: both texts stand.
#[test]
fn files_a_new_file_stands_at_the_path_of_a_new_page() {
    let free = [Rename(A, "f/d.outline"), Rest];
    let mut cases = Vec::new();
    for go in [0, 1, 3, 6, 12] {
        for two in [
            [NewPage("a"), NewFile(A, None)],
            [NewFile(A, None), NewPage("a")],
        ] {
            cases.push([&free[..], &[two[0], Go(go), two[1]]].concat());
        }
    }
    let mut stats = Stats::default();
    for steps in cases {
        for org in [false, true] {
            // One order at a time: which of the two Holon sees first decides
            // if they become one page.
            for order in ORDERS {
                stats.case(&Case {
                    org,
                    merges: true,
                    orders: vec![order.to_vec()],
                    steps: steps.clone(),
                });
            }
        }
    }
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![5, LAST, 3, 6, 0, 1]],
        steps: vec![
            DeletePage("@1"),
            Go(9),
            Rename("#0", "f/d.outline"),
            Rest,
            RenameFolder("f", "g"),
            NewFile("+3", Some("n1")),
            Wait(3),
            Carry(Carried {
                to_at: 1,
                paste_first: true,
                ..carry("#0", 1, "*1", CarryWhat::CutAlone)
            }),
            Wait(6),
            NewPageBelow("@0", "c", 7),
            Edit("#0", Op::Delete, 7),
            Wait(19),
            NewPage("a"),
            Go(6),
            NewFile("+0", None),
            CopyFile("#2", "+3"),
            Go(3),
            Rest,
            Holon("@0", Op::AddBelow, 6),
            Go(5),
            Carry(Carried {
                to_at: 0,
                between: 9,
                ..carry("#1", 3, "*0", CarryWhat::CutWithAllBelow)
            }),
            Go(6),
        ],
    });
    stats.report();
    let one = stats.excused.get(super::judge::ONE_PATH);
    assert!(one.is_some_and(|n| *n > 0), "{:?}", stats.excused);
}

/// Cases that the draw found, each with its own trace.
#[test]
fn files_the_small_reds_of_the_draw() {
    let cases = [
        Case {
            org: true,
            merges: true,
            orders: vec![vec![0, LAST, 6, 7, 7, 6], vec![LAST, 6, 3, LAST, 3]],
            steps: vec![
                Edit("#2", Op::Delete, 3),
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "#0",
                    to_at: 7,
                    what: CarryWhat::Copy,
                    paste_first: false,
                    between: 2,
                    typed: None,
                }),
                NewPageBelow("@0", "c more", 6),
                Rest,
                Edit("#0", Op::Delete, 6),
                Rest,
                DeleteFile("#0"),
                Rest,
                BringBack,
                Rest,
                DeleteFile("#0"),
                Go(10),
                BringBack,
                Move {
                    page: "@2",
                    at: 4,
                    to: "@0",
                    to_at: 3,
                },
                Rename("#0", "+0"),
                Rest,
                Holon("@1", Op::Add, 3),
                Rest,
                Carry(Carried {
                    from: "#2",
                    at: 4,
                    to: "*0",
                    to_at: 5,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 0,
                    typed: None,
                }),
                Hang,
                Checkout(true),
            ],
        },
        Case {
            org: false,
            merges: false,
            orders: vec![vec![0, 0, LAST], vec![4, 5, LAST, LAST]],
            steps: vec![
                Move {
                    page: "@0",
                    at: 6,
                    to: "@1",
                    to_at: 7,
                },
                Go(3),
                Rest,
                Rename("#1", "+0"),
                Go(4),
                Rest,
                Move {
                    page: "@1",
                    at: 2,
                    to: "@1",
                    to_at: 2,
                },
                Wait(9),
                Edit("#0", Op::Delete, 4),
                Edit("#2", Op::Add, 7),
                Wait(11),
                Rename("#2", "+2"),
                Wait(1),
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 4,
                        count: 3,
                        to: 0,
                    },
                ),
                Wait(13),
                Name("@0", "n"),
                ShiftHolon(
                    "@1",
                    Shift {
                        at: 2,
                        count: 3,
                        to: 3,
                    },
                ),
                Wait(3),
                Rest,
                Edit("#2", Op::Delete, 2),
                Go(9),
                Rest,
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![LAST, 4, 6], vec![0, 4, 2, 4]],
            steps: vec![
                Carry(Carried {
                    from: "#0",
                    at: 0,
                    to: "#0",
                    to_at: 3,
                    what: CarryWhat::Copy,
                    paste_first: false,
                    between: 3,
                    typed: None,
                }),
                Checkout(true),
                Rest,
                DeletePage("@0"),
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "#0",
                    to_at: 7,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 9,
                    typed: None,
                }),
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                Closed("f", true),
                Checkout(false),
                Rest,
                Edit("#0", Op::Add, 2),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![LAST, 7, 7, LAST, LAST, 4], vec![0, 0, 2, 6, 7]],
            steps: vec![
                Holon("@2", Op::AddBelow, 3),
                Carry(Carried {
                    from: "#0",
                    at: 0,
                    to: "*0",
                    to_at: 6,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 4,
                    typed: None,
                }),
                Rest,
                NewFile("+2", None),
                Holon("@1", Op::Add, 7),
                Rest,
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 0,
                        count: 3,
                        to: 0,
                    },
                ),
                Name("@1", "n"),
                Name("@1", "c more"),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![1], vec![4, 1, 7, 3, 5, LAST, LAST]],
            steps: vec![
                Move {
                    page: "@2",
                    at: 1,
                    to: "@0",
                    to_at: 0,
                },
                Wait(15),
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                RenameFolder("f", "g"),
                CopyFile("#0", "+3"),
                Go(4),
                Rest,
                Rename("#1", "+1"),
                Wait(1),
                Rest,
                Placeholder("#0", true),
                NewPageBelow("@0", "d", 5),
                Edit("#0", Op::Delete, 5),
                Go(5),
                Rename("#1", "+1"),
                Move {
                    page: "@2",
                    at: 6,
                    to: "@2",
                    to_at: 2,
                },
                Wait(5),
                Under("@0", "@1"),
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![1, 7, 4], vec![LAST, 1]],
            steps: vec![
                Conflict("#2", true),
                Name("@0", "b"),
                Holon("@2", Op::AddBelow, 2),
                Rest,
                Carry(Carried {
                    from: "#0",
                    at: 0,
                    to: "*0",
                    to_at: 5,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 8,
                    typed: None,
                }),
                DeleteFile("#0"),
                Holon("@0", Op::Replace, 5),
                Rest,
                SaveLate(5),
                ShiftIn(
                    "#2",
                    Shift {
                        at: 3,
                        count: 2,
                        to: 1,
                    },
                ),
                Rest,
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![LAST, LAST, LAST, 2], vec![7, 6, 1, 4]],
            steps: vec![
                Name("@2", "b"),
                Wait(3),
                Rest,
                Holon("@0", Op::Replace, 6),
                Rest,
                SaveLate(6),
                Wait(0),
                Rest,
                NewPageBelow("@0", "d", 7),
                Carry(Carried {
                    from: "#0",
                    at: 7,
                    to: "*0",
                    to_at: 7,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 7,
                    typed: None,
                }),
                Go(7),
                Placeholder("#0", true),
                Carry(Carried {
                    from: "#0",
                    at: 4,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 9,
                    typed: None,
                }),
                Wait(4),
                Rest,
                Carry(Carried {
                    from: "#2",
                    at: 7,
                    to: "*0",
                    to_at: 5,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 6,
                    typed: Some(Typed::BeforeTheSaves(1)),
                }),
                ShiftIn(
                    "#0",
                    Shift {
                        at: 3,
                        count: 1,
                        to: 0,
                    },
                ),
                Carry(Carried {
                    from: "#0",
                    at: 6,
                    to: "*1",
                    to_at: 6,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 0,
                    typed: None,
                }),
                Go(10),
                Placeholder("", false),
                Edit("#2", Op::Add, 7),
                Wait(3),
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                RenameFolder("f", "g"),
                Go(9),
                CopyFile("#2", "+1"),
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![LAST, LAST, 7, 2, 6, 2], vec![6, 2, 5, 4, 6, 0, LAST]],
            steps: vec![
                Move {
                    page: "@0",
                    at: 7,
                    to: "@1",
                    to_at: 1,
                },
                Rest,
                NewPageBelow("@0", "c", 1),
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*0",
                    to_at: 1,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 1,
                    typed: None,
                }),
                NewPageBelow("@0", "b", 5),
                Rest,
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*0",
                    to_at: 1,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 1,
                    typed: None,
                }),
                Rest,
                Holon("@2", Op::Append, 6),
                Name("@0", "c"),
                Holon("@2", Op::Add, 6),
                Placeholder("#1", true),
                Edit("#0", Op::AddBelow, 6),
                Rest,
                Move {
                    page: "@2",
                    at: 6,
                    to: "@2",
                    to_at: 4,
                },
                Rest,
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![2, LAST], vec![4, LAST, 6]],
            steps: vec![
                Holon("@2", Op::Add, 6),
                Rest,
                NewFile("+3", None),
                CopyFile("#0", "+0"),
                Rest,
                ShiftHolon(
                    "@0",
                    Shift {
                        at: 2,
                        count: 2,
                        to: 3,
                    },
                ),
                Under("@0", "@2"),
                Rename("#1", "+2"),
                Placeholder("#0", true),
                DeleteFile("#2"),
                Name("@0", "d"),
                Edit("#2", Op::Append, 5),
                ShiftHolon(
                    "@0",
                    Shift {
                        at: 2,
                        count: 3,
                        to: 2,
                    },
                ),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![0, LAST, LAST], vec![LAST, LAST]],
            steps: vec![
                DeleteFile("#0"),
                Go(10),
                BringBack,
                Holon("@0", Op::Add, 0),
                Rename("#0", "+0"),
                Rest,
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![0, LAST, LAST], vec![LAST, LAST]],
            steps: vec![
                DeleteFile("#0"),
                Go(10),
                BringBack,
                Name("@0", "n"),
                Rename("#0", "+0"),
                Rest,
            ],
        },
    ];
    let mut stats = Stats::default();
    let mut red = Vec::new();
    for (n, case) in cases.iter().enumerate() {
        let mut one = Stats::default();
        one.case(case);
        if !one.reds.is_empty() {
            red.push(n);
            println!("RED CASE {n}");
            let shown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| one.report()));
            assert!(shown.is_err());
        }
        stats.case(case);
    }
    assert!(red.is_empty(), "{red:?}");
    stats.report();
    let many = stats.excused.get(super::judge::MANY_FILES);
    assert!(many.is_some_and(|n| *n > 0), "{:?}", stats.excused);
    for name in [
        super::judge::NEWER_TITLE,
        super::judge::BESIDE_A_PLACEHOLDER,
        super::judge::TWO_FACTS,
    ] {
        assert!(stats.times_excused(name) > 0, "{name}: {:?}", stats.excused);
    }
}

/// The person deletes the file while a job takes its text in: the refused copy
/// is the only file then, so no notice tells of two files.
#[test]
fn files_a_home_goes_while_a_job_takes_its_text_in() {
    let case = Case {
        org: true,
        merges: false,
        orders: vec![vec![0, LAST, LAST, LAST, 4]],
        steps: vec![
            Holon("@0", Op::AddBelow, 5),
            Go(10),
            CopyFile("#0", "+2"),
            Rest,
            Placeholder("#1", true),
            ShiftIn(
                "#2",
                Shift {
                    at: 3,
                    count: 1,
                    to: 3,
                },
            ),
            Go(8),
            Holon("@0", Op::AddBelow, 2),
            Go(1),
            DeleteFile("#0"),
            Go(1),
            Under("@2", "@1"),
            Holon("@0", Op::Append, 3),
            Go(3),
            Placeholder("", false),
            Holon("@0", Op::Replace, 6),
            Rest,
            SaveLate(6),
            Rest,
            Under("@2", "@0"),
            Go(5),
        ],
    };
    let mut stats = Stats::default();
    stats.case(&case);
    stats.report();
    let older = "an older file is the file of the page now, and a kept copy has the later text of the line";
    assert!(stats.times_excused(older) > 0, "{:?}", stats.excused);
}

/// Cases of the draw that ended in a crash or never came to rest.
#[test]
fn files_steps_that_crashed_come_to_their_end() {
    let last_three_go_down = Shift {
        at: 3,
        count: 3,
        to: 4,
    };
    let one_line = |at, to| Shift { at, count: 1, to };
    let with_all_below = |from, at, to, to_at| Carried {
        to_at,
        ..carry(from, at, to, CarryWhat::CutWithAllBelow)
    };
    let cases: [(&[&[usize]], Vec<Step>); 6] = [
        // A line that waits for another file is deleted with its page.
        (
            &[&[0], &[1], &[LAST]],
            vec![
                Carry(carry(B, 1, A, CarryWhat::CutAlone)),
                Readable(A, false),
                Go(7),
                Readable(B, false),
                Rest,
                DeletePage("p2"),
                Readable(A, true),
                Go(1),
                Readable(B, true),
            ],
        ),
        // The slot of a renamed file is taken in.
        (
            &[&[1, LAST, 2, LAST, LAST, 4, 4], &[0, LAST]],
            vec![
                Holon("@0", Op::Append, 6),
                Go(6),
                ShiftIn("#0", last_three_go_down),
                Holon("@2", Op::Delete, 5),
                Name("@2", "d"),
            ],
        ),
        // Two files that went have records, and each take-in reads the other one.
        (
            &[&[LAST, 2, 7], &[5, 1, 6]],
            vec![
                NoSwap,
                NewPageBelow("@0", "d", 4),
                Carry(Carried {
                    paste_first: true,
                    between: 5,
                    ..with_all_below("#0", 4, "*0", 5)
                }),
                Placeholder("#2", true),
                Edit("#1", Op::Delete, 5),
                Rest,
                ShiftHolon("@1", one_line(4, 4)),
                ShiftHolon("@0", Shift { count: 2, ..one_line(1, 3) }),
                Rest,
                Rename("#0", "+2"),
                Carry(Carried {
                    to_at: 6,
                    between: 1,
                    typed: Some(Typed::BeforeTheSaves(4)),
                    ..carry("#2", 5, "*0", CarryWhat::Copy)
                }),
                Rest,
                Carry(Carried {
                    between: 1,
                    ..with_all_below("#1", 5, "*1", 6)
                }),
                Rest,
                Placeholder("", false),
                Holon("@2", Op::Append, 0),
                Move {
                    page: "@0",
                    at: 3,
                    to: "@1",
                    to_at: 5,
                },
                NewPage("c"),
                Rest,
            ],
        ),
        // No name is free for the last file.
        (
            &[&[0], &[5]],
            vec![
                Closed("f", true),
                NewFile("+0", None),
                NewFile("+0", None),
                NewFile("+0", None),
                CopyFile(A, "+0"),
            ],
        ),
        // Holon gives the page of a slot another name, and its file is back.
        (
            &[&[LAST, 6, 2, LAST, LAST, 7], &[LAST, 1, LAST, 7, LAST]],
            vec![
                ShiftHolon("@2", Shift { at: 3, count: 2, to: 1 }),
                Rest,
                Carry(Carried {
                    to_at: 4,
                    typed: Some(Typed::BetweenTheSaves(11)),
                    ..carry("#0", 2, "*0", CarryWhat::Copy)
                }),
                Readable("#1", false),
                Readable("!0", true),
                Holon("@0", Op::Replace, 0),
                Rest,
                SaveLate(0),
                Name("@1", "n"),
                DeleteFile("#0"),
                Go(6),
                BringBack,
                Carry(Carried {
                    to_at: 7,
                    between: 5,
                    typed: Some(Typed::BeforeTheSaves(9)),
                    ..carry("#2", 1, "#2", CarryWhat::CutAlone)
                }),
                ShiftHolon("@0", Shift { at: 7, count: 3, to: 3 }),
                Holon("@0", Op::AddBelow, 1),
            ],
        ),
        // Only slots can be read again.
        (
            &[&[5], &[1, 6, LAST, 1]],
            vec![
                Conflict("#1", true),
                Holon("@0", Op::Add, 7),
                Go(6),
                Readable("#0", false),
                NewFile("+2", Some("n1")),
                Wait(1),
                Rest,
                Checkout(true),
                Go(11),
                DeleteFile("#0"),
                Go(11),
                BringBack,
                Go(10),
                DeleteFile("#0"),
                Go(11),
                BringBack,
                Wait(13),
                Holon("@1", Op::Delete, 5),
                Readable("!0", true),
                Name("@1", "n"),
                DeleteFile("#2"),
                Wait(13),
                Rest,
            ],
        ),
    ];
    let mut stats = Stats::default();
    for (orders, steps) in cases {
        for org in [false, true] {
            for merges in [false, true] {
                stats.case(&Case {
                    org,
                    merges,
                    orders: orders.iter().map(|order| order.to_vec()).collect(),
                    steps: steps.clone(),
                });
            }
        }
    }
    stats.report();
}

/// A line waits, the user empties its file, and what the line waits for comes.
#[test]
fn files_a_file_is_emptied_while_a_line_of_it_waits() {
    let mut cases = Vec::new();
    for what in [CarryWhat::CutAlone, CarryWhat::Copy] {
        for from_unread in [false, true] {
            let mut steps = vec![Carry(carry(A, 1, B, what))];
            steps.extend(from_unread.then_some(Readable(A, false)));
            steps.push(Go(12));
            steps.extend([Edit(B, Op::Delete, 0); 9]);
            steps.push(Rest);
            steps.extend(from_unread.then_some(Readable(A, true)));
            steps.extend([Edit(A, Op::Append, 0), Wait(31_000), Rest]);
            // One order in each case: the line that the user removed from both
            // files stays only when Holon saw it in its new file.
            cases.extend(vec![steps; ORDERS.len()]);
        }
    }
    in_orders(cases, 1);
}
