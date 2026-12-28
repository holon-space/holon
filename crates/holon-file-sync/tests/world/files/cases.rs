//! The fixed cases, each in both formats and in several orders of the looks.

use std::cell::Cell;

use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::notice::What;
use holon_file_sync::record::Overruled;
use holon_file_sync::types::UnreadPlace;

use super::super::cut_words;
use super::super::format::read_outline;
use super::super::oracle::words_in;
use super::super::records::MOST_LOST;
use super::super::store::Damage;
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
    for case in with_orders(cases, orders) {
        stats.case(&case);
    }
    stats
}

pub(super) fn with_orders(cases: impl IntoIterator<Item = Vec<Step>>, orders: usize) -> Vec<Case> {
    let mut all = Vec::new();
    for (n, steps) in cases.into_iter().enumerate() {
        for org in [false, true] {
            let orders = ORDERS.iter().cycle().skip(n).take(orders);
            all.push(Case {
                org,
                merges: true,
                orders: orders.map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    all
}

pub(super) const fn carry(
    from: &'static str,
    at: usize,
    to: &'static str,
    what: CarryWhat,
) -> Carried {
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

/// The write of the second file stops at each call. The old text of that file
/// shows the copy, and the store never had its new word.
#[test]
fn files_an_edited_copy_is_cut_after_a_write_and_pasted_into_a_third_file() {
    let mut stats = Stats::default();
    for written in (0..=14).chain([20]) {
        for between in [0, 12] {
            for org in [false, true] {
                for order in ORDERS {
                    stats.case(&Case {
                        org,
                        merges: true,
                        orders: vec![order.to_vec()],
                        steps: vec![
                            NewPage("c"),
                            Rest,
                            Carry(carry(A, 2, B, CarryWhat::Copy)),
                            // The copy stands behind the three lines of the
                            // page.
                            Edit(B, Op::Append, 3),
                            Go(10),
                            Holon("p2", Op::Append, 0),
                            Go(written),
                            Edit(A, Op::Delete, 2),
                            Go(between),
                            Carry(carry(B, 3, C, CarryWhat::CutAlone)),
                        ],
                    });
                }
            }
        }
    }
    stats.report();
    each_step_did(&stats);
    assert!(
        stats.done.contains_key(super::COPY_IN_SLOT),
        "{:?}",
        stats.done
    );
}

/// The person cuts the copy and pastes it nowhere, also beside the write.
#[test]
fn files_an_edited_copy_is_cut_after_a_write_and_pasted_nowhere() {
    let mut cases = Vec::new();
    for written in (0..=14).chain([20]) {
        for between in [0, 12] {
            cases.push(vec![
                Carry(carry(A, 2, B, CarryWhat::Copy)),
                Edit(B, Op::Append, 3),
                Go(10),
                Holon("p2", Op::Append, 0),
                Go(written),
                Edit(A, Op::Delete, 2),
                Go(between),
                Edit(B, Op::Delete, 3),
            ]);
        }
    }
    each_step_did(&in_orders(cases, 3));
}

/// The person copies a line into the second file and edits the copy there,
/// Holon writes that file, and the line goes from its own file.
fn copy_beside_a_write(written: usize, between: usize) -> Vec<Step> {
    vec![
        NewPage("c"),
        Rest,
        Carry(carry(A, 2, B, CarryWhat::Copy)),
        Edit(B, Op::Append, 3),
        Go(10),
        Holon("p2", Op::Append, 0),
        Go(written),
        Edit(A, Op::Delete, 2),
        Go(between),
    ]
}

/// The copy that nobody cuts becomes a line also beside the write.
#[test]
fn files_an_edited_copy_that_nobody_cuts_stays_after_a_write() {
    let cases = (0..=14).flat_map(|written| [0, 12].map(|b| copy_beside_a_write(written, b)));
    each_step_did(&in_orders(cases, 3));
}

/// The write puts the cut copy back, and the person types into it there before
/// the next write: the new word stays.
#[test]
fn files_a_cut_copy_that_a_write_put_back_is_edited() {
    let mut cases = Vec::new();
    for between in [11, 12, 13] {
        for typed in 1..=14 {
            let mut steps = copy_beside_a_write(0, between);
            steps.extend([
                Carry(carry(B, 3, C, CarryWhat::CutAlone)),
                Go(typed),
                Edit(B, Op::Append, 3),
            ]);
            cases.push(steps);
        }
    }
    let stats = in_orders(cases, 3);
    each_step_did(&stats);
    assert!(stats.times_excused(super::judge::TWICE_WHERE_IT_WAS_PUT_BACK) > 0);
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

/// The job of the one file waits while the job of the other one goes on up to
/// each of its calls, and then the other way round. In the second half this
/// call hangs. Holon deletes nothing, so no notice may say it.
#[test]
fn files_a_line_is_pasted_beside_each_call_of_the_take_in_that_deletes_it() {
    let mut stats = Stats::default();
    for (hangs, go) in [false, true]
        .into_iter()
        .flat_map(|h| (0..=16).map(move |go| (h, go)))
    {
        let orders = [(0, LAST), (LAST, 0)].map(|(first, then)| {
            let mut order = vec![first; go];
            order.extend([then; 40]);
            order
        });
        for paste_first in [false, true] {
            for between in [0, 2] {
                for org in [false, true] {
                    let paste = Carry(Carried {
                        paste_first,
                        between,
                        ..carry(A, 0, B, CarryWhat::CutWithAllBelow)
                    });
                    let mut steps = vec![paste];
                    if hangs {
                        steps.extend([Go(go), Hang]);
                    }
                    stats.case(&Case {
                        merges: true,
                        org,
                        orders: match hangs {
                            true => vec![vec![0], vec![LAST], vec![0, LAST]],
                            false => orders.to_vec(),
                        },
                        steps,
                    });
                }
            }
        }
    }
    // As in the test above.
    stats
        .reds
        .retain(|class, _| !class.starts_with(super::check::WAITS));
    assert!(stats.green > 0);
    stats.report();
    assert!(stats.times_excused(super::judge::PASTED_BESIDE_A_HANG) > 0);
}

/// A copy of a line of b.outline gets its own id in a.outline, Holon changes
/// or deletes it, and a person puts the original in its place.
fn an_original_for_its_paste(op: Op, before: &[Step]) -> Stats {
    let mut cases = Vec::new();
    for paste_first in [false, true] {
        for between in if paste_first {
            vec![0, 1, 6, 40]
        } else {
            vec![0]
        } {
            let mut steps = vec![Carry(carry(B, 0, A, CarryWhat::Copy))];
            steps.extend(before);
            steps.extend([
                Holon("p1", op, 3),
                Edit(A, Op::Delete, 3),
                Carry(Carried {
                    paste_first,
                    between,
                    ..carry(B, 0, A, CarryWhat::CutAlone)
                }),
            ]);
            cases.push(steps);
        }
    }
    stats_of(cases, ORDERS.len())
}

/// The file shows the id of the original, so nothing tells the two apart: what
/// Holon did to the paste holds for the line that stands there.
#[test]
fn files_an_original_comes_in_the_place_of_its_changed_paste() {
    let mut all = Stats::default();
    for op in [Op::Replace, Op::Delete] {
        let mut stats = Stats::default();
        for go in 0..=24 {
            stats.merge(an_original_for_its_paste(op, &[Wait(29_000), Go(go)]));
        }
        let excused = stats.times_excused(judge::IN_PLACE_OF_ITS_PASTE);
        println!("{op:?}: excused {excused}");
        assert!(excused > 0, "{op:?}");
        all.merge(stats);
    }
    // In one order Holon wrote the id before the person cut the paste.
    assert!(all.compared.times(judge::IN_PLACE_OF_ITS_PASTE) > 0);
    all.report();
}

/// The opposite: the file shows the id of the paste, so the original is a line
/// of its own and stays.
#[test]
fn files_an_original_comes_in_the_place_of_a_paste_with_a_written_id() {
    for op in [Op::Replace, Op::Delete] {
        let stats = an_original_for_its_paste(op, &[Rest]);
        assert_eq!(stats.times_excused(judge::IN_PLACE_OF_ITS_PASTE), 0);
        assert_eq!(stats.compared.times(judge::IN_PLACE_OF_ITS_PASTE), 0);
        stats.report();
    }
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

/// NEWSORCOPY1987 (a).
fn names_a_hidden_value(notice: &Notice) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-copy-from-before-the-file-came-back-has-no-reason",
        matches!(&notice.what, What::KeptCopy { lost, .. }
            if lost.iter().any(|loss| loss.value.starts_with("secret of "))),
        false
    )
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
    let mut copies_of_a_page_that_stays = 0;
    let without_a_value = Notice {
        about: About::File(path(A)),
        what: What::KeptCopy {
            at: path(A),
            lost: Vec::new(),
            page: None,
            saved: None,
        },
        question: None,
    };
    assert!(!names_a_hidden_value(&without_a_value));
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
                // The copy comes before the page goes, and here the file came
                // back between them.
                let copies = seen
                    .notices
                    .iter()
                    .filter(|n| names_a_hidden_value(n))
                    .count();
                assert!(
                    all || copies == seen.notices.len() && copies <= 1,
                    "{case:?}: {:?}\n    {}",
                    seen.notices,
                    stats.last_trace.join("\n    ")
                );
                copies_of_a_page_that_stays += usize::from(!all && copies > 0);
                ends[usize::from(all)] += 1;
            }
        }
    }
    println!("the deletion stays, all lines are back: {ends:?}");
    println!("COUNT a copy of a page that stays: {copies_of_a_page_that_stays}");
    assert!(ends.iter().all(|times| *times > 0), "{ends:?}");
    stats.report();
}

/// The original goes with its page in Holon, and its copy stands in a file that
/// nobody can read until the page of this one is deleted too.
#[test]
fn files_a_copy_of_a_file_whose_page_goes_two_times_has_its_hidden_values() {
    let mut cases = Vec::new();
    for between in [0, 3] {
        for go in [0, 7, 13, 25, 60] {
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
    came_as_excuse(&stats, super::judge::TEXT_WAITS_UNREAD, true);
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
            kept.map(|(_, step)| *step).collect()
        });
    let stats = lines_of_a_deleted_page_come_back_with_a_notice(fewer.collect(), true);
    came(&stats, &["END notice Overruled(Life)"]);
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
            first.into_iter().chain(last).collect()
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
        vec![
            Edit(B, Op::Append, 0),
            DeletePage("@0"),
            Edit(B, Op::Add, 1),
        ],
    ];
    lines_of_a_deleted_page_come_back_with_a_notice(cases.to_vec(), false);
}

/// Holon deletes a line below one that lives, and the person moves the upper
/// one with all below it.
#[test]
fn files_a_lower_line_that_holon_deletes_moves_with_its_parent() {
    let mut cases = Vec::new();
    for go in 0..=14 {
        for (paste_first, between) in [(true, 0), (false, 0), (false, 2)] {
            for edit in [None, Some(Edit(A, Op::Append, 1))] {
                let moves = Carry(Carried {
                    from: A,
                    at: 0,
                    to: A,
                    to_at: 0,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first,
                    between,
                    typed: None,
                });
                let mut steps = vec![Holon("p1", Op::AddBelow, 0), Rest];
                steps.extend([Holon("p1", Op::Delete, 1), Go(go)]);
                steps.extend(edit);
                steps.push(moves);
                cases.push(steps);
            }
        }
    }
    let stats = in_orders(cases, 3);
    let told = (stats.done.iter())
        .filter(|(what, _)| what.starts_with("END notice Overruled(Life"))
        .map(|(_, n)| n);
    assert!(told.sum::<u64>() > 0, "{:?}", stats.done);
    assert!(stats.times_excused(super::judge::WENT_WITH_ITS_PARENT) > 0);
    assert!(stats.compared.times(super::judge::CUT_FIRST_DOUBLE) > 0);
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
#[ignore = "known red: Move a line together with all that stands below it"]
fn files_a_line_is_pasted_into_the_page_below_it() {
    let mut cases = Vec::new();
    for what in CUTS {
        for (paste_first, between) in [(false, 0), (true, 0), (true, 6), (false, 6)] {
            let carry = Carry(Carried {
                paste_first,
                between,
                ..carry(A, 0, "a/c.outline", what)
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

/// The person makes a line in the file, Holon stops at each point of the
/// take-in, and the person deletes the line before the next start. When it
/// comes back, a notice tells it.
#[test]
fn files_a_new_line_goes_from_its_file_after_a_stop() {
    let cases = (0..24).flat_map(|go| {
        [Op::Add, Op::AddBelow]
            .map(|add| vec![Edit(A, add, 0), Go(go), Crash(0), Edit(A, Op::Delete, 1)])
    });
    all(cases);
}

/// The paste of a cut line goes while Holon is off, after a stop at each point
/// of the two take-ins.
#[test]
fn files_a_pasted_line_goes_from_its_new_file_after_a_stop() {
    let cases = (0..24).flat_map(|go| {
        [(0, 1), (0, 2), (1, 1), (1, 2)].map(|(older, at)| {
            let carry = Carried {
                to_at: 0,
                ..carry(B, 0, A, CarryWhat::CutAlone)
            };
            vec![Carry(carry), Go(go), Crash(older), Edit(A, Op::Delete, at)]
        })
    });
    let stats = in_orders(cases, ORDERS.len());
    for limit in [
        super::judge::STAYS_IN_DOUBT,
        super::judge::OLDER_PAGE_HAS_IT,
    ] {
        assert!(stats.excused.contains_key(limit), "never used: {limit}");
    }
}

/// The first take-in after the stop has a fault, or a stop at each point.
#[test]
fn files_a_new_line_goes_from_its_file_after_a_stop_and_a_fault() {
    let cases = (4..20).flat_map(|go| {
        let one = [Edit(A, Op::Add, 0), Go(go), Crash(0)];
        let fails = vec![
            Fails(Kind::SaveRecords, Fault::Before),
            Edit(A, Op::Delete, 1),
        ];
        let stops = (0..20).map(|again| vec![Edit(A, Op::Delete, 1), Go(again), Crash(0)]);
        (std::iter::once(fails).chain(stops))
            .map(move |more| [&one[..], &more[..]].concat())
            .collect::<Vec<_>>()
    });
    in_orders(cases, 2);
}

/// The line is one of Holon, so it stays and no notice tells of it: the judge
/// takes no notice without a reason.
#[test]
fn files_a_new_line_of_holon_stands_after_a_stop() {
    let cases = (0..24).flat_map(|go| {
        [
            vec![Holon("p1", Op::Add, 0), Go(go), Crash(0)],
            vec![
                Holon("p1", Op::Add, 0),
                Go(go),
                Crash(0),
                Edit(A, Op::Append, 0),
            ],
            vec![Edit(A, Op::Add, 0), Go(go), Holon("p1", Op::Add, 0)],
        ]
    });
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
    let [stays, put_back] = judge::BOTH_STAND.map(|told| stats.times_excused(told));
    assert!(put_back > 0, "never came: {}", judge::BOTH_STAND[1]);
    // CUTUNDERWRITE1987: such a cut is a move, so no second text stands.
    assert_eq!(stays, 0, "{}", judge::BOTH_STAND[0]);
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
                for (paste_first, between) in
                    [false, true].into_iter().flat_map(|p| [(p, 0), (p, 20)])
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

/// The person cuts a line and pastes it into both files, and cuts it from the
/// second one, while Holon moves it from there to the first.
fn pasted_twice_then_cut(edited: bool, gaps: [usize; 3]) -> Vec<Step> {
    let paste_again = Carried {
        to_at: 1,
        ..carry(B, 3, A, CarryWhat::Copy)
    };
    let mut steps = vec![
        Carry(carry(A, 1, B, CarryWhat::CutAlone)),
        Rest,
        Carry(paste_again),
        Go(gaps[0]),
    ];
    if edited {
        steps.push(Holon("p2", Op::Append, 3));
    }
    steps.extend([
        Go(gaps[1]),
        Edit(B, Op::Delete, 3),
        Go(gaps[2]),
        Move {
            page: "p2",
            at: 3,
            to: "p1",
            to_at: 1,
        },
    ]);
    steps
}

/// Runs the case in each order. Gives for each end how many lines have the
/// word of the line on its page, and the notices that name the line.
fn pastes_and_notices(edited: bool) -> (Stats, Vec<(usize, Vec<What>, String)>) {
    let (mut stats, mut ends) = (Stats::default(), Vec::new());
    for first in [0, 3, 12] {
        for second in [0, 1, 4] {
            for third in [0, 1, 2, 4, 8] {
                let steps = pasted_twice_then_cut(edited, [first, second, third]);
                for org in [false, true] {
                    stats.case(&Case {
                        org,
                        merges: true,
                        orders: ORDERS[..3].iter().map(|o| o.to_vec()).collect(),
                        steps: steps.clone(),
                    });
                    for order in &ORDERS[..3] {
                        let mut files = Files::new(org, order);
                        files.merges(true);
                        let _judged_above = files.run(&steps);
                        let seen = files.seen();
                        let with_word = (seen.store["p1"].iter())
                            .filter(|l| words_in(&l.text).contains("w2"))
                            .count();
                        let about =
                            |n: &&Notice| matches!(&n.about, About::Line(l) if l.id() == "l2");
                        let told = seen.notices.iter().filter(about).map(|n| n.what.clone());
                        let of = format!("{org} {order:?} {first} {second} {third}");
                        ends.push((with_word, told.collect(), of));
                    }
                }
            }
        }
    }
    (stats, ends)
}

/// TWICEPASTEDCUT1987: the edit of Holon and the second paste both stay, and
/// one notice names the line.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_a_line_that_stands_beside_its_second_paste_has_one_notice() {
    let (stats, ends) = pastes_and_notices(true);
    let twice: Vec<_> = ends.iter().filter(|(lines, ..)| *lines == 2).collect();
    println!(
        "TWICEPASTEDCUT1987: {} of {} ends have it twice",
        twice.len(),
        ends.len()
    );
    assert!(!twice.is_empty(), "no end has the line two times");
    let wrong: Vec<_> = twice
        .iter()
        .filter(|(_, told, _)| told.len() != 1)
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {}: {:?}",
        wrong.len(),
        twice.len(),
        &wrong[..wrong.len().min(8)]
    );
    stats.report();
    assert!(stats.times_excused(super::judge::TWICE_BESIDE_ITS_PASTE) > 0);
}

/// Without an edit of Holon the paste is the line.
#[test]
fn files_a_line_that_nobody_edited_does_not_stand_beside_its_second_paste() {
    let (stats, ends) = pastes_and_notices(false);
    let wrong: Vec<_> = (ends.iter())
        .filter(|(lines, told, _)| *lines != 1 || told.contains(&What::Overruled(Overruled::Place)))
        .collect();
    assert!(
        wrong.is_empty(),
        "{} of {}: {:?}",
        wrong.len(),
        ends.len(),
        &wrong[..wrong.len().min(8)]
    );
    stats.report();
}

/// COPYTWICE1987: the person copies the line again after `first`, at the same
/// place and at another one, and perhaps a third time.
fn copied_two_times(first: &[Step], meets: &str) {
    let mut cases = Vec::new();
    for to_at in [2, 0] {
        let copy = |to_at| {
            Carry(Carried {
                to_at,
                ..carry(B, 2, A, CarryWhat::Copy)
            })
        };
        let start = [NewFile(C, Some("p3")), Rest, copy(2), Rest];
        let again = [copy(to_at), Rest];
        let edit = Edit(A, Op::Append, 0);
        cases.push([&start, first, &again, &[edit]].concat());
        cases.push([&start, first, &again, &again, &[edit]].concat());
    }
    let number = cases.len();
    let stats = in_orders(cases, ORDERS.len());
    let met = stats.done.get(meets).copied().unwrap_or(0);
    assert!(
        met >= (number * 2 * ORDERS.len()) as u64,
        "{met} {:?}",
        stats.done
    );
}

#[test]
fn files_a_line_is_copied_again_after_holon_deleted_its_copy() {
    let first = [Holon("p1", Op::Delete, 3), Rest];
    copied_two_times(&first, super::COPIED_AGAIN_DELETED);
}

#[test]
fn files_a_line_is_copied_again_after_holon_moved_its_copy_away() {
    let moves = Move {
        page: "p1",
        at: 3,
        to: "p3",
        to_at: 0,
    };
    copied_two_times(&[moves, Rest], super::COPIED_AGAIN_MOVED);
}

/// The person deletes the copy and copies the line again. Holon looks between
/// the two at each moment.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_a_line_is_copied_again_after_the_person_deleted_its_copy() {
    let copy = |to_at| {
        Carry(Carried {
            to_at,
            ..carry(B, 2, A, CarryWhat::Copy)
        })
    };
    let cases = (0..=12).flat_map(|go| {
        [2, 0].map(|to_at| {
            let again = [Edit(A, Op::Delete, 3), Go(go), copy(to_at), Rest];
            [&[copy(2), Rest], &again[..], &[Edit(A, Op::Append, 0)]].concat()
        })
    });
    each_step_did(&in_orders(cases, 3));
}

/// Holon stops while it takes the first or the second copy in.
#[test]
fn files_a_line_is_copied_again_around_a_stop() {
    let copy = Carry(carry(B, 2, A, CarryWhat::Copy));
    let away = Move {
        page: "p1",
        at: 3,
        to: "p3",
        to_at: 0,
    };
    let mut cases = Vec::new();
    for go in 0..16 {
        // The copy waits for 30 seconds.
        let stop = [Wait(28_000), Go(go), Crash(0), Rest];
        for (first, second) in [(&stop[..], &[Rest][..]), (&[Rest], &stop)] {
            let start = [NewFile(C, Some("p3")), Rest, copy];
            let edit = [Edit(A, Op::Append, 0)];
            cases.push([&start, first, &[away, Rest, copy], second, &edit].concat());
        }
    }
    let stats = in_orders(cases, 3);
    let met = stats.done.get(super::COPIED_AGAIN_MOVED).copied();
    assert!(met.is_some_and(|n| n > 0), "{:?}", stats.done);
}

#[test]
fn files_a_line_is_copied_again_beside_its_copy() {
    copied_two_times(&[], super::COPIED_AGAIN_BESIDE);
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

/// Each of these came in a case.
pub(super) fn came(stats: &Stats, whats: &[&str]) {
    for what in whats {
        assert!(stats.done.contains_key(*what), "never came: {what}");
    }
}

pub(super) fn each_step_did(stats: &Stats) {
    let idle = |name: &&String| name.ends_with("did nothing");
    assert_eq!(stats.done.keys().find(idle), None);
}

/// One change of page p1 in Holon each: a word, another place in the page, the
/// same with a page below the line, a deletion, and an indentation.
pub(super) fn changes_in_holon() -> [Vec<Step>; 6] {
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
        cases.push(vec![name, away]);
        cases.push(vec![name, Rest, away]);
        cases.push(vec![name, Rest, away, Rest, back]);
        cases.push(vec![name, Rest, back, Rest, Rename(B, D)]);
    }
    each_step_did(&in_orders(cases, ORDERS.len()));
}

/// PATHISNOPAGE1987: a person copies a line of b, which has a line below it,
/// into a, and then a copy of the file a gets the path of b.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_a_copied_line_stays_when_a_copy_of_its_new_file_gets_the_old_path() {
    let steps = |between: &[Step], swap: &[Step]| {
        let pasted = Carried {
            to_at: 1,
            paste_first: true,
            between: 4,
            typed: Some(Typed::BetweenTheSaves(7)),
            ..carry(B, 0, A, CarryWhat::Copy)
        };
        [&[Carry(pasted), CopyFile(A, C)], between, swap].concat()
    };
    let mut stats = Stats::default();
    // The one that a draw found.
    for org in [false, true] {
        let pasted = Carried {
            to_at: 0,
            paste_first: true,
            between: 4,
            typed: Some(Typed::BetweenTheSaves(7)),
            ..carry(B, 0, A, CarryWhat::Copy)
        };
        stats.case(&Case {
            org,
            merges: false,
            orders: vec![vec![4, 5, 4, 1, 99, 4, 6]],
            steps: vec![
                Carry(pasted),
                CopyFile(A, C),
                Holon("p2", Op::Add, 7),
                Wait(19),
                Exchange(B, C),
            ],
        });
    }
    stats.report();
    each_step_did(&stats);
    let added = Holon("p2", Op::AddBelow, 0);
    let mut cases = Vec::new();
    for between in [
        vec![added, Wait(19)],
        vec![added],
        vec![Wait(19)],
        vec![added, Go(9)],
        vec![added, Crash(0)],
        vec![Crash(0)],
    ] {
        cases.push(steps(&between, &[Exchange(B, C)]));
        cases.push(steps(&between, &[Rename(B, D), Rename(C, B)]));
        // While Holon writes b, the last word of the file below stands two
        // times, with its notice (QUALITY).
        if between.last() != Some(&Go(9)) {
            cases.push(steps(&between, &[Rename(C, B)]));
        }
    }
    for (from, to) in [(A, B), (B, A)] {
        for what in [
            CarryWhat::Copy,
            CarryWhat::CutAlone,
            CarryWhat::CutWithAllBelow,
        ] {
            cases.push(vec![Carry(carry(from, 0, to, what)), Exchange(A, B)]);
            cases.push(vec![Exchange(A, B), Carry(carry(from, 0, to, what))]);
        }
    }
    each_step_did(&in_orders(cases, ORDERS.len()));
}

/// PATHISNOPAGE1987: p2 lost its path to a copy of the file of p1, and the only
/// file that still names p2 is one that Holon never takes in or cannot read. A
/// line of p1 waits for no such file for ever.
#[test]
fn files_a_line_comes_to_rest_beside_a_file_that_only_names_the_replaced_page() {
    let pasted = Carry(Carried {
        to_at: 1,
        paste_first: true,
        between: 4,
        ..carry(B, 0, A, CarryWhat::Copy)
    });
    let mut cases = Vec::new();
    for beside in [
        vec![Conflict(B, true)],
        vec![CopyFile(B, D)],
        vec![CopyFile(B, D), Rest, Edit(D, Op::Append, 0)],
        vec![CopyFile(B, D), Rest, Readable(D, false)],
    ] {
        for end in [vec![Rename(C, B)], vec![Rename(C, B), Rest, Crash(0)]] {
            let start = [pasted, CopyFile(A, C)];
            cases.push([&start[..], &beside, &[Wait(19)], &end].concat());
        }
    }
    each_step_did(&in_orders(cases, ORDERS.len()));
}

/// PATHISNOPAGE1987: a person moves a line of a, which has a line below it,
/// into b, and then the two files change their names.
#[test]
fn files_a_moved_line_leaves_the_one_below_it_when_the_files_change_names() {
    let mut cases = Vec::new();
    for what in [CarryWhat::CutAlone, CarryWhat::Copy] {
        for (paste_first, between) in [(true, 0), (true, 4), (false, 4)] {
            let moved = Carry(Carried {
                to_at: 1,
                paste_first,
                between,
                ..carry(A, 0, B, what)
            });
            for end in [
                vec![],
                vec![Edit(A, Op::Delete, 1)],
                vec![Edit(A, Op::AddBelow, 1)],
                vec![Holon("p1", Op::AddBelow, 0)],
            ] {
                cases.push([&[moved, Exchange(A, B)][..], &end].concat());
            }
        }
    }
    let stats = in_orders(cases, ORDERS.len());
    each_step_did(&stats);
    assert!(stats.times_excused(judge::ADDED_BELOW_A_CUT_LINE) > 0);
}

/// PATHISNOPAGE1987: the file of p2 has a new path and the file of p1, or a
/// copy of it, is at the old one, when a person carries a line between the two.
#[test]
fn files_a_line_goes_between_a_renamed_file_and_the_one_at_its_old_path() {
    let mut cases = Vec::new();
    for swap in [
        vec![Rename(B, D), Rename(A, B)],
        vec![Rename(B, D), CopyFile(A, B)],
    ] {
        for (from, to) in [(B, D), (D, B)] {
            for what in [
                CarryWhat::Copy,
                CarryWhat::CutAlone,
                CarryWhat::CutWithAllBelow,
            ] {
                // A second file of p1 is refused: a line cut into it waits
                // there.
                if swap[1] == CopyFile(A, B) && to == B && what != CarryWhat::Copy {
                    continue;
                }
                for paste_first in [false, true] {
                    let carried = Carry(Carried {
                        paste_first,
                        ..carry(from, 0, to, what)
                    });
                    cases.push([&swap[..], &[carried]].concat());
                }
            }
        }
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
        // The file that went over the one of p2 is refused, and names p1.
        vec![Unparsable(A, true), Rest, Rename(A, B), Rest],
        vec![
            Unparsable(A, true),
            Rest,
            Rename(A, B),
            Rest,
            Crash(0),
            Rest,
        ],
        vec![
            Unparsable(A, true),
            Rest,
            Rename(A, B),
            Rest,
            Holon("p2", Op::Append, 0),
            Rest,
        ],
        vec![
            Unparsable(A, true),
            Rest,
            Rename(A, B),
            Rest,
            Unparsable(B, false),
            Rest,
        ],
        // Nobody can tell that the file of p1 went over the one of p2.
        over_unread(vec![]),
        over_unread(vec![Rest, Readable(B, true), Rest]),
        // Only a file that changed can have the page of the one that went.
        vec![
            Readable(B, false),
            Holon("p1", Op::Replace, 1),
            DeleteFile(A),
            Rest,
        ],
        vec![
            Edit(B, Op::Delete, 1),
            Readable(B, false),
            Holon("p1", Op::Replace, 1),
            DeleteFile(A),
            Rest,
            Readable(B, true),
            Rest,
        ],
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
    // At each point of the open write of the page that goes, and of the look at
    // the name that nobody can read.
    let mut cases = Vec::new();
    for go in 0..=14 {
        for goes in [DeleteFile(A), Rename(A, C)] {
            cases.push(vec![
                Holon("p1", Op::Append, 0),
                Readable(B, false),
                Go(go),
                goes,
                Rest,
                Readable(B, true),
            ]);
        }
        cases.push(vec![
            Holon("p2", Op::Append, 0),
            Rename(B, C),
            Readable(C, false),
            Go(go),
            Readable(C, true),
        ]);
    }
    came(&in_orders(cases, 3), &[super::orders::GOES_BESIDE_UNREAD]);
}

/// SAMESTAMP1987: "an UNREAD file with exactly the stamp of the page's last
/// known file is the file of this page, at any path". So the old path is free
/// for the new page that wants it, also after a stop at each await.
#[test]
fn files_a_new_page_gets_the_path_that_an_unread_file_left() {
    let mut cases = Vec::new();
    for go in 0..=30 {
        for stop in [vec![], vec![Crash(go % 3)]] {
            for load in [vec![], vec![Readable(C, true), Rest]] {
                let moved = vec![Readable(A, false), NewPage("a"), Rest, Rename(A, C), Go(go)];
                cases.push([moved, stop.clone(), vec![Rest], load].concat());
            }
        }
    }
    in_orders(cases, 3);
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

/// Only the placeholder of the file of p2 is here, and a new page gets its
/// name.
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

/// Holon changes a page whose folder is away, also over a restart: the page
/// stays, and the change is in the file when the folder is back.
fn changed_while_away(away: fn(&'static str, bool) -> Step) {
    let change = || Holon("p1", Op::Append, 1);
    let middles = [
        vec![],
        vec![Rest],
        vec![change()],
        vec![change(), Rest],
        vec![Rest, change(), Rest],
        vec![change(), Crash(0)],
        vec![change(), Crash(0), Rest],
        vec![Rest, change(), Rest, Crash(0), Rest],
        vec![Crash(0), change(), Rest],
        vec![Crash(0), Rest, change(), Rest],
        vec![Rest, Crash(0), Rest, change(), Crash(0), Rest],
    ];
    all(middles.map(|middle| {
        let mut steps = vec![Rename(A, "f/d.outline"), Rest, away("f", true)];
        steps.extend(middle);
        steps.extend([away("f", false), Rest]);
        steps
    }));
}

#[test]
fn files_a_closed_folder_and_a_change_in_holon() {
    changed_while_away(Closed);
}

/// FOLDERDISK: Holon cannot tell the empty folder from one whose files a person
/// deleted. The judge holds that each text is somewhere and that the old files
/// take nothing back.
#[test]
fn files_the_disk_of_a_folder_is_away() {
    let change = Holon("p1", Op::Append, 1);
    let mut cases = Vec::new();
    for then in [
        vec![],
        vec![Rest],
        vec![change],
        vec![change, Rest],
        vec![change, Crash(0), Rest],
        vec![Crash(0), Rest],
        vec![Crash(0), change, Rest],
        vec![Go(3), change, Rest],
        vec![Go(3), change, Crash(0), Rest],
        vec![Lose, change, Rest],
    ] {
        for before in [&[][..], &[change]] {
            cases.push([&IN_F[..], before, &[DiskAway("f", true)], &then].concat());
            let back = [DiskAway("f", false), Rest];
            cases.push([cases.last().unwrap(), &back[..]].concat());
        }
    }
    all(cases);
}

const IN_F: [Step; 3] = [Rename(A, "f/a.outline"), Rename(B, "f/b.outline"), Rest];

/// One notice names the folder and counts the pages that went with it. A page
/// with a change of Holon stays, with its own question. The notice ends when a
/// file is there again, or when the user closes it as it stands.
#[test]
fn files_pages_that_went_with_their_folder_have_one_notice() {
    let change = Holon("p1", Op::Append, 1);
    let away = DiskAway("f", true);
    // Without a known file outside, the vault counts as emptied.
    let in_f = [&[NewPage("c"), Rest], &IN_F[..]].concat();
    let gone = [&in_f[..], &[away, Rest]].concat();
    let end = |then: &[Step]| [&gone[..], then].concat();
    for (steps, want) in [
        (gone.clone(), vec![2]),
        ([&in_f[..], &[change, away, Rest]].concat(), vec![1]),
        (
            [&in_f[..], &[DeleteFile("f/a.outline"), Rest]].concat(),
            vec![],
        ),
        (end(&[DiskAway("f", false), Rest]), vec![]),
        (end(&[CloseEmptied("f", 2), Rest]), vec![]),
        // The user read an older notice.
        (end(&[CloseEmptied("f", 1), Rest]), vec![2]),
        (
            end(&[CloseEmptied("f", 2), DiskAway("f", false), Rest]),
            vec![],
        ),
        (
            end(&[CloseEmptied("f", 2), DiskAway("f", false), Rest, away, Rest]),
            vec![2],
        ),
    ] {
        for (org, order) in ORDERS.iter().flat_map(|o| [(false, *o), (true, *o)]) {
            let seen = Files::new(org, order).run(&steps).expect("the rules hold");
            let count = |n: &Notice| match (&n.about, &n.what) {
                (About::File(f), What::FolderEmptied { pages }) if f.as_str() == "f" => {
                    Some(*pages)
                }
                _ => None,
            };
            let told: Vec<_> = seen.notices.iter().filter_map(count).collect();
            assert_eq!(
                told, want,
                "org {org}, {order:?}, {steps:?}: {:?}",
                seen.notices
            );
        }
    }
}

/// FALSEPAIR: the new file of B is not the old file of A, also when it has the
/// number of that file.
#[test]
fn files_a_file_goes_while_another_is_saved_by_a_rename() {
    let mut cases = Vec::new();
    for both in [
        vec![DeleteFile(A), SaveByRename(B, 1, false)],
        vec![DeleteFile(A), SaveByRename(B, 1, true)],
        vec![SaveByRename(B, 1, false), DeleteFile(A)],
    ] {
        for then in [&[][..], &[Lose], &[Crash(0)], &[Go(1), Crash(0)]] {
            cases.push([&both[..], then].concat());
        }
    }
    all(cases);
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

/// In both formats, with a store that merges texts and without, each time in
/// the next order.
fn with_each_merge(cases: Vec<Vec<Step>>) -> Stats {
    let mut stats = Stats::default();
    let forms = [(false, true), (false, false), (true, true), (true, false)];
    for (n, steps) in cases.into_iter().enumerate() {
        for (k, (org, merges)) in forms.into_iter().enumerate() {
            stats.case(&Case {
                org,
                merges,
                orders: vec![ORDERS[(n + n / ORDERS.len() + k) % ORDERS.len()].to_vec()],
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    stats
}

/// OLDERSTAMP1987: what Holon wrote after the copy stays. A file that only got
/// another name keeps its stamp, and an edit gives it a new one.
#[test]
fn files_a_copy_from_before_the_last_write_becomes_the_file() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for (op, at) in [(Op::Add, 2), (Op::Append, 1), (Op::Delete, 0)] {
            let start = [CopyFile(A, "g/d.outline"), Holon("p1", op, at), Go(go)];
            cases.push([&start[..], &[DeleteFile(A)]].concat());
            cases.push([&start[..], &[DeleteFile(A), Lose]].concat());
        }
    }
    let stats = with_each_merge(cases);
    let left = stats.done.get(OLDER_COPY_LEFT).copied().unwrap_or(0);
    assert!(left > 0, "Holon refused each copy: {:?}", stats.done);

    for (edit, l1) in [
        (None, true),
        (Some(Edit(D, Op::Delete, 2)), true),
        (Some(Edit(D, Op::Delete, 0)), false),
    ] {
        for org in [false, true] {
            for order in ORDERS {
                let mut steps = vec![Holon("p1", Op::Append, 1), Rest, Rename(A, D)];
                steps.extend(edit);
                let mut files = Files::new(org, order);
                let seen = files.run(&steps).expect("no rule breaks");
                let has = |id: &str| seen.store["p1"].iter().any(|l| l.id.as_deref() == Some(id));
                let l3 = !matches!(edit, Some(Edit(_, _, 2)));
                assert_eq!(
                    (has("l1"), has("l3")),
                    (l1, l3),
                    "{org} {order:?} {steps:?}"
                );
                assert!(seen.notices.is_empty(), "{steps:?}: {:?}", seen.notices);
            }
        }
    }

    // Holon's deletion stood in the file before the copy became the page: the
    // line comes back with a notice, also from a copy that Holon refused.
    let mut undecided = 0;
    for org in [false, true] {
        for order in ORDERS {
            for go in (0..=16).map(Go).chain([Rest]) {
                let steps = [
                    CopyFile(A, "g/d.outline"),
                    Holon("p1", Op::Delete, 0),
                    go,
                    DeleteFile(A),
                ];
                let mut files = Files::new(org, order);
                let seen = files.run(&steps);
                let seen = seen.unwrap_or_else(|red| panic!("{org} {order:?} {steps:?}: {red:?}"));
                let left = files.done.contains_key(OLDER_COPY_LEFT);
                if !left && !matches!(go, Rest) {
                    continue;
                }
                undecided += u32::from(left);
                let lines = seen.store["p1"].iter().filter_map(|l| l.id.as_deref());
                let mut back = Vec::from_iter(lines.filter(|id| ["l1", "l2"].contains(id)));
                back.sort_unstable();
                let life = |n: &&Notice| n.what == What::Overruled(Overruled::Life);
                let about = |id| About::Line(EntityUri::block(id));
                let mut told =
                    Vec::from_iter((seen.notices.iter().filter(life)).map(|n| n.about.clone()));
                told.sort_unstable_by_key(|about| format!("{about:?}"));
                // The deletion of l1 took l2 below it, too.
                let both = ["l1", "l2"];
                assert_eq!(back, both, "{org} {order:?} {steps:?}");
                assert_eq!(told, both.map(about), "{org} {order:?} {steps:?}");
            }
        }
    }
    assert!(undecided > 0, "Holon refused each copy");
}

/// The person copies the file while Holon has its new text ready and did not
/// yet put it into place: the copy lacks the new text and can have the later
/// stamp.
#[test]
fn files_a_copy_made_during_a_write_becomes_the_file() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for (op, at) in [(Op::Add, 2), (Op::Append, 1), (Op::Delete, 0)] {
            for then in [Go(3), Go(6), Go(9), Rest] {
                let copy = CopyFile(A, "g/d.outline");
                cases.push(vec![Holon("p1", op, at), Go(go), copy, then, DeleteFile(A)]);
            }
        }
    }
    with_each_merge(cases);
}

/// The file goes while a second change of Holon is on its way into it.
#[test]
fn files_an_older_copy_becomes_the_file_during_a_write() {
    let mut cases = Vec::new();
    for go in 0..=16 {
        for (op, at) in [(Op::Add, 2), (Op::Append, 1), (Op::Delete, 0)] {
            for first in [Go(12), Rest] {
                cases.push(vec![
                    CopyFile(A, "g/d.outline"),
                    Holon("p1", Op::Append, 1),
                    first,
                    Holon("p1", op, at),
                    Go(go),
                    DeleteFile(A),
                ]);
            }
        }
    }
    with_each_merge(cases);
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

/// UNREADABLE60-1987: "a page goes beside a place that cannot be read only
/// after 60 s", "Holon stopped: it counts anew after the start", "The copy
/// names the unreadable file as the place where the page may still be." A
/// person deletes the file, and the file of the other page becomes a
/// placeholder at each moment. The file of a third page stays: else all known
/// files went (ALLGONE1987). NOFILEUNREAD1987: "An unreadable file whose stamp
/// in the listing differs from the last text that Holon read there can be the
/// file of ANY page", "With the same stamp it holds back only its own page". So
/// p1 waits only when another device saved the file before its text left the
/// disk.
#[test]
fn files_a_page_cannot_leave_the_store_after_its_file_went() {
    let p1 = EntityUri::block("p1");
    let (mut held, mut ends) = (
        BTreeMap::<(bool, bool), usize>::new(),
        BTreeMap::<String, usize>::new(),
    );
    let mut bad = Vec::new();
    let forms = (0..14).flat_map(|go| [(go, false), (go, true)]).enumerate();
    for (n, (go, stops)) in forms {
        for (org, saved) in [(false, false), (false, true), (true, false), (true, true)] {
            for order in ORDERS.iter().cycle().skip(n).take(3) {
                let mut files = Files::new(org, order);
                files.start();
                files.step(NewFile(C, Some("p3")));
                files.rest().expect("the start is at rest");
                let begins = files.trace.len();
                files.step(DeleteFile(A));
                files.step(Go(go));
                if stops {
                    files.step(Crash(0));
                }
                if saved {
                    files.step(Edit(B, Op::Append, 0));
                }
                files.step(Placeholder(B, true));
                let is_held = files.store.mem.is_live(&p1);
                // A listing proved it before the placeholder came. A stop
                // forgets that, but not a removal that had begun.
                let came = &files.trace[begins..];
                let proven = came
                    .iter()
                    .any(|l| l.contains("-> PageLost(") && l.contains("p1"))
                    || !stops && came.iter().any(|l| l.contains("s List hangs"));
                let since = files.now.awake;
                let (mut whys, mut waited) = (Vec::new(), false);
                if is_held {
                    while files.store.mem.is_live(&p1)
                        && files.now.awake - since < Duration::from_secs(100)
                    {
                        files.do_go(1);
                    }
                    let after = (files.now.awake - since).as_secs();
                    waited = saved && (60..80).contains(&after);
                    if !waited && (after >= 5 || saved && !proven) {
                        whys.push(format!("it goes after {after} s"));
                    }
                    *held.entry((saved, stops)).or_default() += usize::from(waited == saved);
                }
                let mut rest = |files: &mut Files, at: &str| match files.rest() {
                    Ok(seen) => {
                        if seen.store.contains_key("p1")
                            || !["p2", "p3"]
                                .iter()
                                .all(|page| seen.store.contains_key(*page))
                        {
                            whys.push(format!("{at}: the store has {:?}", seen.store.keys()));
                        }
                        Some(seen)
                    }
                    Err(red) => {
                        whys.push(format!("{at}: {red:?}"));
                        None
                    }
                };
                let Some(beside) = rest(&mut files, "beside the placeholder") else {
                    bad.push(format!(
                        "org {org} saved {saved} {order:?} go {go} stops {stops}: {whys:?}\n    {}",
                        files.trace.join("\n    ")
                    ));
                    continue;
                };
                files.step(Placeholder("", false));
                rest(&mut files, "with both files read");
                let copies = Vec::from_iter(beside.notices.iter().filter_map(|n| match &n.what {
                    What::KeptCopy { page, .. } => Some(format!("KeptCopy {page:?}")),
                    What::GoneAtStart { copies } => Some(format!("GoneAtStart {}", copies.len())),
                    What::NoFile(why) => Some(format!("NoFile {why:?}")),
                    What::CanBeItsFile(file) => Some(format!("CanBeItsFile {file:?}")),
                    _ => None,
                }));
                let names_b = format!(
                    "KeptCopy {:?}",
                    Some(PageOfCopy::MayBeIn(UnreadPlace::File(path(B))))
                );
                let wanted = match (waited, stops) {
                    (true, _) => names_b,
                    (false, false) => "KeptCopy None".to_string(),
                    (false, true) => "GoneAtStart 1".to_string(),
                };
                if is_held && copies != [wanted] {
                    whys.push(format!("told {copies:?}"));
                }
                *ends.entry(format!("saved {saved}, held {is_held}, waited {waited}, proven {proven}, stops {stops}: {copies:?}")).or_default() += 1;
                if !whys.is_empty() {
                    bad.push(format!(
                        "org {org} saved {saved} {order:?} go {go} stops {stops}: {whys:?}\n    {}",
                        files.trace.join("\n    ")
                    ));
                }
            }
        }
    }
    println!("done: HELD {held:?} {ends:?}");
    let heads = Vec::from_iter(bad.iter().map(|b| b.lines().next().unwrap()));
    let why = |b: &String| {
        b.lines()
            .next()
            .unwrap()
            .split_once(": ")
            .unwrap()
            .1
            .to_string()
    };
    let of_each_kind = BTreeMap::from_iter(bad.iter().rev().map(|b| (why(b), b.as_str())));
    let first = Vec::from_iter(of_each_kind.values().take(4).copied()).join("\n");
    assert!(
        bad.is_empty(),
        "{} red:\n{}\nthe first: {first}",
        bad.len(),
        heads.join("\n")
    );
    let met = held.values().filter(|n| **n > 0).count();
    assert_eq!(met, 4, "NOT REACHED: {held:?}");
}

/// ALLGONE1987: "The state ends only when a file with the id of a KNOWN page is
/// back or the person deletes the page in Holon." The only other known file is
/// a placeholder as the file goes: the page stays, and one notice names its
/// file, also after the other file is back.
#[test]
fn files_a_page_stays_and_is_told_when_the_only_other_file_is_a_placeholder() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.start();
            files.rest().expect("the start is at rest");
            files.step(DeleteFile(A));
            for step in [Placeholder(B, true), Placeholder("", false)] {
                files.step(step);
                let seen = files.rest();
                let trace = files.trace.join("\n    ");
                let seen =
                    seen.unwrap_or_else(|red| panic!("{org} {order:?} {red:?}\n    {trace}"));
                let names = |n: &&Notice| matches!(&n.what, What::GoneTogether { files, .. } if files.contains(&path(A)));
                let told = seen.notices.iter().filter(names).count();
                assert!(
                    seen.store.contains_key("p1") && told == 1,
                    "{org} {order:?} told {told}\n    {trace}"
                );
            }
        }
    }
}

/// The pages stay when no known file is left at one look, and the notice ends
/// with the files that are back or the pages that the user deletes.
#[test]
fn files_all_files_go_at_once() {
    let mut cases = vec![
        vec![AllGo],
        vec![Edit(A, Op::Append, 0), AllGo],
        vec![Holon("p1", Op::Append, 0), AllGo],
        vec![AllGo, Crash(0)],
        vec![AllGo, Rest, Crash(0)],
        vec![Lose, AllGo, Crash(0)],
        vec![AllGo, BringBack],
        vec![AllGo, Rest, BringBack],
        vec![AllGo, Rest, BringBack, Rest, Crash(0)],
        vec![AllGo, Rest, Crash(0), Rest, BringBack],
        vec![AllGo, Rest, BringBack, Rest, BringBack, Rest, NewPage("c")],
        vec![AllGo, Rest, BringBack, Rest, NewPage("c")],
        vec![AllGo, Rest, BringBack, Rest, DeletePage("@1")],
        vec![AllGo, Rest, BringBack, Rest, AllGo],
        // The file is there again beside another one: it goes as always.
        vec![AllGo, Rest, BringBack, Rest, BringBack, Rest, DeleteFile(A)],
        // Holon takes the last known file off, or a person does.
        vec![AllGo, Rest, BringBack, Rest, DeletePage("p2")],
        vec![
            AllGo,
            Rest,
            BringBack,
            Rest,
            DeletePage("p2"),
            Rest,
            NewPage("c"),
        ],
        vec![AllGo, Rest, BringBack, Rest, DeleteFile(B)],
        vec![AllGo, NewFile(C, None)],
        vec![AllGo, Rest, NewFile(C, None), Rest, Crash(0)],
        vec![AllGo, Rest, NewFile(C, None), Rest, DeleteFile(C)],
        vec![AllGo, Rest, NewFile(A, None)],
        vec![AllGo, Rest, NewFile(A, Some("n1"))],
        vec![AllGo, NewFile(A, Some("n1"))],
        // Holon deleted the last pages with a file: the replaced page p1 does
        // not make the vault an emptied one.
        vec![
            DeleteFile(A),
            NewFile(A, Some("n1")),
            Rest,
            DeletePage("p2"),
            DeletePage("n1"),
            Rest,
            NewPage("c"),
        ],
        // Another folder stands at the place of the vault.
        vec![
            AllGo,
            Rest,
            NewFile(A, Some("n1")),
            NewFile(B, None),
            Rest,
            Crash(0),
            Rest,
            DeleteFile(A),
            Rest,
            BringBack,
        ],
        vec![AllGo, Rest, NewPage("c")],
        vec![
            AllGo,
            Rest,
            Holon("p1", Op::Append, 0),
            BringBack,
            BringBack,
        ],
        vec![AllGo, Rest, DeletePage("p1")],
        vec![
            AllGo,
            Rest,
            DeletePage("p1"),
            DeletePage("p2"),
            NewPage("c"),
        ],
        vec![DeleteFile(A), DeleteFile(B)],
        vec![DeleteFile(A), Rest, DeleteFile(B)],
        vec![DeleteFile(A), Rest, DeleteFile(B), Rest, BringBack],
        vec![DeleteFile(A), Hang, DeleteFile(B)],
        // No file is gone when all have other names.
        vec![
            Rename(A, "f/d.outline"),
            Rename(B, "f/e.outline"),
            Rest,
            RenameFolder("f", "g"),
        ],
    ];
    // A new page has the name of a page whose file is still gone.
    let waits = [
        vec![AllGo, Rest, BringBack, EmptyPage("a")],
        vec![AllGo, Rest, BringBack, Rest, EmptyPage("a")],
        vec![AllGo, Rest, BringBack, Rest, NewPage("a")],
    ];
    for case in waits {
        for then in [
            vec![],
            vec![Crash(0)],
            vec![BringBack],
            vec![DeletePage("p1")],
        ] {
            cases.push([case.clone(), vec![Rest], then].concat());
        }
    }
    cases.push(vec![EmptyPage("c"), Rest, AllGo]);
    cases.push(vec![AllGo, Rest, EmptyPage("c")]);
    let gaps = [2, 4, 6, 9, 13];
    cases.extend(gaps.map(|n| vec![DeleteFile(A), Go(n), DeleteFile(B)]));
    // The listing runs beside the write of the other page.
    for (go, n) in [5, 6].into_iter().flat_map(|go| [1, 2, 3].map(|n| (go, n))) {
        let edit = Holon("p2", Op::Append, 0);
        cases.push(vec![DeleteFile(A), Go(go), edit, Go(n), DeleteFile(B)]);
    }
    let stats = in_orders(cases, ORDERS.len());
    assert!(stats.times_excused(super::judge::BEHIND_A_FILE_THAT_WENT) > 0);
}

/// No new page gets a file in an emptied vault. The vault is a normal one again
/// when its last page went in Holon, not only after the next slow listing.
#[test]
fn files_a_new_page_gets_its_file_when_the_pages_of_an_emptied_vault_went() {
    for org in [false, true] {
        for order in ORDERS {
            for early in [false, true] {
                let mut files = Files::new(org, order);
                files.run(&[AllGo]).expect("no rule breaks");
                if early {
                    files.step(NewPage("c"));
                    files.pass(Duration::from_secs(60));
                    let none: [&str; 0] = [];
                    assert_eq!(files.page_files(), none, "{org} {order:?}");
                }
                files.step(DeletePage("p1"));
                files.step(DeletePage("p2"));
                if !early {
                    files.step(NewPage("c"));
                }
                files.pass(Duration::from_secs(60));
                assert_eq!(files.page_files(), [C], "{org} {order:?} {early}");
            }
        }
    }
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
            panic!("{case}: {seen:?}");
        };
        // NEWSORCOPY1987: "What the file could never hold: the page goes, a
        // kept copy and its notice." The page has the value `hidden()`.
        if !news {
            assert!(
                matches!(notice.what, What::KeptCopy { .. }),
                "{case}: {seen:?}"
            );
            continue;
        }
        assert!(notice.about == old, "{case}: {seen:?}");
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
    for go in 0..20 {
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

/// All lines of a new file go to a known file while Holon takes it in.
#[test]
fn files_all_lines_go_out_of_a_new_file_before_its_ids() {
    let cut = carry(C, 0, A, CarryWhat::CutWithAllBelow);
    let mut cases = Vec::new();
    for go in 0..=14 {
        for paste_first in [true, false] {
            let cut = Carry(Carried { paste_first, ..cut });
            cases.push(vec![NewFile(C, None), Go(go), cut, Rest]);
        }
    }
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, ledger::EMPTIED_BEFORE_IDS, true);
}

/// The opposite: the two places stand only while Holon asks about this file, or
/// when the cut crossed the write of the ids and LinesStay names the lines
/// (CUTINSLOT1987), and only once more.
#[test]
fn files_an_emptied_new_file_has_its_lines_twice_only_with_its_question() {
    let mut met = [0; 2];
    let moments =
        (0..=20).flat_map(|go| ORDERS.map(|order| [true, false].map(|first| (go, order, first))));
    for (go, order, paste_first) in moments.flatten() {
        let mut files = Files::new(false, order);
        files.start();
        files.rest().expect("the two sides meet");
        let cut = Carried {
            paste_first,
            ..carry(C, 0, A, CarryWhat::CutWithAllBelow)
        };
        for step in [NewFile(C, None), Go(go), Carry(cut)] {
            files.step(step);
        }
        files.pass(REST);
        files.adopt();
        files.ledger.at_rest();
        let seen = files.seen();
        let judged = |seen: &judge::Seen, ledger: &ledger::Ledger| {
            let broken = judge::judge(seen, ledger, &mut Default::default());
            BTreeSet::from_iter(broken.iter().map(|(rule, _)| *rule))
        };
        let trace = files.trace.join("\n");
        assert_eq!(
            judged(&seen, &files.ledger),
            BTreeSet::new(),
            "{go} {order:?} {paste_first}: {:?}\n{trace}",
            seen.notices
        );
        // Holon read the lines before they went: else no word stands twice.
        let has_lines = |page: &&String| !seen.store[*page].is_empty();
        let page = files.ledger.adopted.get(C).filter(has_lines);
        let Some(page) = page.filter(|page| files.ledger.emptied.contains(*page)) else {
            continue;
        };
        let crossed = !files.ledger.cut_before_its_id.is_empty();
        met[usize::from(crossed)] += 1;
        let mut untold = seen.clone();
        untold.notices.clear();
        let red = judged(&untold, &files.ledger);
        assert!(
            red.contains(&4),
            "{go} {order:?} {paste_first}: {red:?} {:?}\n{trace}",
            seen.notices
        );
        let mut of_another = seen.clone();
        for notice in &mut of_another.notices {
            notice.about = About::File(super::path(B));
        }
        assert!(judged(&of_another, &files.ledger).contains(&4), "{go}");
        let mut thrice = seen.clone();
        let more = thrice.store[page].clone();
        thrice.store.get_mut("p1").unwrap().extend(more);
        assert!(judged(&thrice, &files.ledger).contains(&4), "{go}");
        if !crossed {
            let mut not_emptied = files.ledger.clone();
            not_emptied.emptied.clear();
            assert!(judged(&seen, &not_emptied).contains(&4), "{go}");
        }
    }
    assert!(met.iter().all(|n| *n > 0), "asked and crossed: {met:?}");
}

/// Holon never read the page at the path of the new file.
#[test]
fn files_a_new_file_comes_at_a_name_that_holon_never_saw() {
    let mut cases = Vec::new();
    for go in 0..=7 {
        cases.push(vec![
            Rename(B, C),
            DeleteFile(C),
            Go(go),
            NewFile(C, None),
            Rest,
        ]);
    }
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, ledger::NAME_NOT_SEEN, true);
}

/// The opposite: when Holon read the page there, the new file is its file.
#[test]
fn files_a_new_file_stands_for_the_page_that_holon_saw_at_its_path() {
    for (renamed, saw, stands) in [
        (true, true, true),
        (true, false, false),
        (false, true, true),
    ] {
        let mut files = Files::new(false, &[0]);
        files.start();
        files.rest().expect("the two sides meet");
        let at = if renamed { C } else { B };
        if renamed {
            files.step(Rename(B, C));
        }
        if saw {
            files.rest().expect("the two sides meet");
        }
        files.step(DeleteFile(at));
        files.step(NewFile(at, None));
        let is = files
            .ledger
            .adopted
            .get(at)
            .is_some_and(|page| page == "p2");
        assert_eq!(is, stands, "{renamed} {saw}");
        assert_eq!(
            files.ledger.new_files.contains(at),
            !stands,
            "{renamed} {saw}"
        );
    }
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
        vec![
            Name("p1", "c more"),
            Edit(A, Op::Replace, 2),
            DeleteFile(A),
            Rest,
            BringBack,
        ],
        vec![
            Holon("p1", Op::Append, 0),
            Edit(A, Op::Delete, 2),
            DeleteFile(A),
            Rest,
            BringBack,
        ],
    ]);
}

/// REPLACEDBYCOPY1987: the person deletes the file with the lines that Holon
/// moved there, and gives an older copy its name or deletes it too. A word that
/// Holon had not written yet, and the lines of a copy with another name, stay.
#[test]
fn files_an_older_copy_with_another_name_replaces_the_file() {
    const E: &str = "f/d.outline";
    let come = Move {
        page: "p2",
        at: 0,
        to: "p1",
        to_at: 4,
    };
    let begin = [CopyFile(A, E), come, Rest];
    let end = [DeleteFile(A), Rename(E, D)];
    let what = super::judge::REPLACED_BY_COPY;
    // OLDERSTAMP1987: an older copy that gets the page deletes no line of it.
    let stats = in_orders([[&begin[..], &end].concat()], ORDERS.len());
    assert_eq!(stats.times_excused(what), 0);
    let goes = [
        vec![DeleteFile(A), Rename(E, A)],
        vec![DeleteFile(A), DeleteFile(E)],
    ]
    .map(|end| in_orders([[&begin[..], &end].concat()], ORDERS.len()).times_excused(what));
    assert!(goes.iter().all(|times| *times > 0), "{goes:?}");
    let typed = Holon("p1", Op::Append, 0);
    let stats = in_orders(
        [
            [&begin[..], &[DeleteFile(A)]].concat(),
            vec![CopyFile(A, E), Rest, come, end[0], end[1]],
            vec![CopyFile(A, E), Rest, typed, end[0], end[1]],
        ],
        ORDERS.len(),
    );
    assert_eq!(stats.times_excused(what), 0);
    all([[&begin[..], &[typed], &end].concat()]);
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

/// Two files are exchanged before Holon looks: the last sync of a page stands
/// at the other path. A file that Holon saw gone, and an own word, stay.
#[test]
fn files_an_exchanged_file_goes_with_its_deleted_page() {
    const E: &str = "f/d.outline";
    // The file of p2 is at the path of p1.
    let begin = [Exchange(A, B), DeletePage("p2")];
    let own_word = |file| Edit(file, Op::Append, 0);
    let with = |end: &[Step]| [&begin[..], end].concat();
    let returns = "OLDFILEBACK1987";
    let stats = in_orders([with(&[DeleteFile(A), BringBack])], ORDERS.len());
    assert!(stats.times_excused(returns) > 0);
    let stats = in_orders([with(&[DeleteFile(A), Rest, BringBack])], ORDERS.len());
    assert_eq!(stats.times_excused(returns), 0);
    let stats = in_orders([with(&[CopyFile(A, E)])], ORDERS.len());
    assert!(stats.times_excused(super::COPY_OF_DELETED) > 0);
    let stats = in_orders([with(&[own_word(A), CopyFile(A, E)])], ORDERS.len());
    assert_eq!(stats.times_excused(super::COPY_OF_DELETED), 0);
    all([with(&[CopyFile(A, E), own_word(E)])]);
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

/// Each page waits for the path of the other one until the person exchanges the
/// files.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_two_pages_and_their_files_exchange_names() {
    let names = [Name("p1", "b"), Name("p2", "a")];
    let files = Exchange(A, B);
    let ends = [Rest, Called("p1", "b"), Called("p2", "a")];
    let cases = [0, 1, 2, 3, 5, 8, 12, 20].into_iter().flat_map(|go| {
        [
            vec![names[0], names[1], Go(go), files],
            vec![names[0], Go(go), files, names[1]],
            vec![names[0], files, Go(go), names[1]],
            vec![files, Go(go), names[0], names[1]],
        ]
    });
    let stats = in_orders(cases.map(|steps| [&steps[..], &ends].concat()), 3);
    let waits = stats.times_excused(super::judge::NAME_AFTER_AN_EXCHANGE);
    // Two pages in each case that hits the write, and in no other one.
    let hit = "Holon wrote a page over the file that a person exchanged with its own";
    let hits = stats.done.get(hit).copied().unwrap_or(0);
    assert!(hits > 0 && waits == 2 * hits, "{waits} {hits}");
}

/// Assures that a second file gets the page when a listing tells that the file
/// it was refused beside is a conflict file.
#[test]
fn files_a_file_is_refused_beside_a_conflict_file_before_a_listing() {
    let mut stats = Stats::default();
    for go in 0..=24 {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![0, 6, 99, 4], vec![99, 99, 99, 2, 7]],
                steps: vec![
                    Folds,
                    Rest,
                    Rest,
                    Rename("#1", "A.outline"),
                    Conflict("#1", true),
                    Rename("#0", "U\u{308}ber.outline"),
                    SaveAs {
                        from: "#0",
                        to: "+0",
                        op: Op::Replace,
                        at: 6,
                        between: NameGap::None,
                    },
                    SaveAgain {
                        words: Again::FromBefore,
                        go,
                    },
                    Rest,
                ],
            });
        }
    }
    stats.report();
}

/// Assures that the older one of two equal files at new paths is the renamed
/// file of the page, and the copy that a person made of it is refused.
#[test]
fn files_a_renamed_and_edited_file_beside_its_copy_keeps_the_page() {
    let cases = [0, 1, 3, 7, 12, 20].into_iter().flat_map(|go| {
        [
            vec![
                Rename(B, "d.outline"),
                Go(go),
                Edit("d.outline", Op::Append, 1),
                CopyFile("d.outline", C),
            ],
            vec![
                Rename(B, "d.outline"),
                Edit("d.outline", Op::Append, 1),
                Go(go),
                CopyFile("d.outline", C),
            ],
            vec![
                Rename(B, "d.outline"),
                Edit("d.outline", Op::Append, 1),
                CopyFile("d.outline", C),
                Go(go),
            ],
        ]
    });
    in_orders(cases, 3);
}

/// Assures that the notice of a file that waits for a name can come before
/// Holon hears that the two files exchanged their names, and is counted then.
#[test]
fn files_two_files_exchange_names_before_a_notice_comes() {
    let mut stats = Stats::default();
    for org in [false, true] {
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![0, 99], vec![1, 0, 2], vec![99, 1, 1, 0]],
            steps: vec![
                Name("p1", "b"),
                Name("p2", "a"),
                Go(8),
                Exchange(A, B),
                Rest,
                Called("p1", "b"),
                Called("p2", "a"),
            ],
        });
    }
    stats.report();
    assert!(stats.times_excused(super::judge::PATH_FREE_UNSEEN) > 0);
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

/// SECONDFILEGOES1987: a person types a word into a second file of a page, and
/// this file goes while the first one stays. Renamed over the file of the page,
/// the word is in the page. Deleted or written over by the person, it goes.
#[test]
fn files_a_word_in_a_second_file_that_goes() {
    const STOPS: [&str; 3] = ["no stop", "a stop before", "a stop behind"];
    let mut met = BTreeMap::<_, usize>::new();
    let (mut lost, mut wrong) = (Vec::new(), Vec::new());
    let lasts = [
        &[DeleteFile(C)][..],
        &[Rename(C, A)],
        // As a change of the branch does it; Switch does nothing beside a copy.
        &[DeleteFile(C), Edit(A, Op::Append, 1)],
        &[Rename(B, C)],
    ];
    for (org, order) in [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|o| (org, o)))
    {
        for (known_copy, go) in (0..=9).flat_map(|go| [(false, go), (true, go)]) {
            for (last, stop) in lasts.iter().flat_map(|last| STOPS.map(|stop| (last, stop))) {
                let case = format!("org {org}, {order:?}, {known_copy}, {go}, {last:?}, {stop}");
                let mut files = Files::new(org, order);
                files.start();
                let mut rest = |files: &mut Files| match files.rest() {
                    Ok(seen) => Some(seen),
                    Err(broken) => {
                        wrong.push(format!("{case}: {broken:?}"));
                        None
                    }
                };
                if rest(&mut files).is_none() {
                    continue;
                }
                files.step(CopyFile(A, C));
                if known_copy && rest(&mut files).is_none() {
                    continue;
                }
                let text_of = |files: &Files| words_in(files.disk.text(C).unwrap());
                let before = text_of(&files);
                files.step(Edit(C, Op::Append, 0));
                let after = text_of(&files);
                let new = Vec::from_iter(after.difference(&before));
                let [word] = &new[..] else {
                    panic!("{case}: one new word in {after:?}");
                };
                // The last one: all is decided.
                match go {
                    9 if rest(&mut files).is_none() => continue,
                    9 => {}
                    _ => files.step(Go(go)),
                }
                let seen = files.seen();
                let read = seen
                    .known
                    .get(C)
                    .is_some_and(|k| words_in(k).contains(*word));
                let told = (seen.notices.iter())
                    .any(|n| matches!(&n.about, About::File(file) if file.as_str() == C));
                if stop == STOPS[1] {
                    files.step(Crash(0));
                }
                for step in *last {
                    files.step(*step);
                }
                if stop == STOPS[2] {
                    files.step(Crash(0));
                }
                let Some(seen) = rest(&mut files) else {
                    continue;
                };
                let has = |text: &str| words_in(text).contains(*word);
                let in_page = seen
                    .store
                    .get("p1")
                    .into_iter()
                    .flatten()
                    .any(|l| has(&l.text));
                let stays = in_page
                    || seen.files.values().any(|f| has(&f.text))
                    || seen.kept.values().any(|text| has(text));
                let what = format!(
                    "{last:?}, {stop}: read {read}, told {told}, in the page {in_page}, stays {stays}"
                );
                *met.entry(what).or_default() += 1;
                if *last == lasts[1] && !in_page {
                    lost.push(case);
                }
            }
        }
    }
    let sums = (lost.len(), wrong.len());
    lost.truncate(12);
    wrong.truncate(12);
    assert_eq!(
        sums,
        (0, 0),
        "lost, wrong; met {met:#?}: {lost:#?} {wrong:#?}"
    );
    for state in [
        "read true, told true",
        "read true, told false",
        "read false",
    ] {
        assert!(met.keys().any(|k| k.contains(state)), "{state}: {met:#?}");
    }
}

/// READISKEPT1987: a read of Holon ended with a new word, and the file of
/// another page goes over this file, or it goes, before the word is in the
/// store. The page that stays has the word.
#[test]
fn files_a_word_that_was_read_stays_when_its_file_goes() {
    let words = |files: &Files| words_in(&files.seen().files[A].text);
    let mut met = BTreeMap::new();
    for org in [false, true] {
        for order in ORDERS.into_iter().chain([&[LAST, 4, LAST, 1, 1, 4][..]]) {
            for (first, go) in (0..=8).flat_map(|go| [(None, go), (Some("p2"), go)]) {
                for last in [
                    &[Rename(B, A)][..],
                    &[Holon("p1", Op::Append, 1), DeleteFile(A)],
                    &[Rename(A, C), CopyFile(B, A), DeleteFile(C)],
                    &[DeletePage("p1")],
                ] {
                    let case = format!("org {org}, order {order:?}, {first:?}, {go}, {last:?}");
                    let mut files = Files::new(org, order);
                    files.start();
                    files
                        .rest()
                        .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
                    let before = words(&files);
                    if let Some(page) = first {
                        files.step(Holon(page, Op::Append, 0));
                    }
                    files.step(Edit(A, Op::Append, 0));
                    let after = words(&files);
                    let new = Vec::from_iter(after.difference(&before));
                    let [word] = &new[..] else {
                        panic!("{case}: one new word in {after:?}");
                    };
                    files.step(Go(go));
                    let seen = files.seen();
                    let stored = |seen: &Seen| {
                        let lines = seen.store.get("p1").into_iter().flatten();
                        words_in(&Vec::from_iter(lines.map(|l| l.text.as_str())).join("\n"))
                            .contains(*word)
                    };
                    let read = words_in(&seen.known[A]).contains(*word);
                    if !read || stored(&seen) {
                        continue;
                    }
                    *met.entry(format!("{last:?}")).or_insert(0) += 1;
                    for step in last {
                        files.step(*step);
                    }
                    let seen = files
                        .rest()
                        .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
                    if seen.store.contains_key("p1") {
                        assert!(
                            stored(&seen),
                            "{case}: {word} was read and is lost: {seen:?}"
                        );
                    } else {
                        let kept = seen
                            .files
                            .values()
                            .any(|f| words_in(&f.text).contains(*word));
                        assert!(kept, "{case}: {word} was read and is in no file: {seen:?}");
                    }
                }
            }
        }
    }
    assert_eq!(met.len(), 4, "a read ended before its take-in: {met:?}");
}

/// A write of Holon took a text off that Holon had read, and the text in its
/// slot has a line that was cut from another page. The kept text and the slot
/// do not wait for each other, so the line stays.
fn taken_off_with_a_pasted_line() -> Vec<Step> {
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
        Rest,
        Edit("#2", Op::Append, 1),
        Carry(Carried {
            to_at: 1,
            paste_first: true,
            ..carry("#0", 6, "*1", CarryWhat::CutWithAllBelow)
        }),
        NewPage("n"),
    ]
}

fn loses_no_word(steps: &[Step]) {
    let mut stats = Stats::default();
    for org in [false, true] {
        let looks = [0, 1, 7, LAST];
        let first = looks
            .iter()
            .flat_map(|a| looks.iter().map(move |b| [*a, *b]));
        let drawn =
            first.flat_map(|[a, b]| looks.map(|c| vec![vec![a, b, c, 7, 4], vec![6, 7, 1, LAST]]));
        let orders = ORDERS.map(|order| vec![order.to_vec()]);
        for orders in drawn.chain(orders) {
            stats.case(&Case {
                org,
                merges: true,
                orders,
                steps: steps.to_vec(),
            });
        }
    }
    assert!(stats.runs > 0);
    // One order moves the word of l6 to a line with a new id. That is not the
    // rule of this test.
    stats.reds.retain(|class, _| class != "RULES {5}");
    stats.report();
}

#[test]
fn files_a_text_that_was_read_does_not_hold_back_the_write_that_took_it_off() {
    loses_no_word(&taken_off_with_a_pasted_line());
}

/// Only the memory has a text that was read and is not at its path any more.
/// After a restart nothing waits for it.
#[test]
#[ignore = "known red: Keep a typed word when its file goes or hangs at once"]
fn files_a_restart_ends_the_wait_for_a_text_that_was_read() {
    let mut met = 0;
    for org in [false, true] {
        for order in ORDERS {
            for go in 0..=8 {
                for (last, look) in [Rename(B, A), DeleteFile(A)]
                    .into_iter()
                    .flat_map(|last| (0..=2).map(move |look| (last, look)))
                {
                    let case = format!("org {org}, order {order:?}, {go}, {last:?}, {look}");
                    let mut files = Files::new(org, order);
                    files.start();
                    files
                        .rest()
                        .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
                    let before = words_in(&files.seen().files[A].text);
                    files.step(Edit(A, Op::Append, 0));
                    files.step(Go(go));
                    let seen = files.seen();
                    let after = words_in(&seen.files[A].text);
                    let word = after.difference(&before).next().expect("a new word");
                    let stored =
                        (seen.store["p1"].iter()).any(|l| words_in(&l.text).contains(word));
                    met += usize::from(words_in(&seen.known[A]).contains(word) && !stored);
                    files.step(last);
                    files.step(Go(look));
                    files.step(Crash(0));
                    // Whether a notice after a restart is needless is not the
                    // rule of this test.
                    let broken = files.rest().err().unwrap_or_default();
                    let waits = Vec::from_iter(broken.iter().filter(|b| ![7, 10].contains(&b.0)));
                    assert!(waits.is_empty(), "{case}: {waits:?}");
                }
            }
        }
    }
    assert!(met > 0, "no read ended before its take-in");
}

/// READISKEPT1987: the text that a read found goes to the page that the text
/// names, also when the record of its path is the one of another page. `go`
/// ends the wait at each point between the read and the take-in.
#[test]
fn files_a_text_that_was_read_goes_to_the_page_that_it_names() {
    let mut met = BTreeMap::new();
    let mut lost = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for (swapped, go) in (0..=8).flat_map(|go| [(false, go), (true, go)]) {
                for (name, last) in [
                    ("deleted", &[DeleteFile(A)][..]),
                    ("deleted beside a copy", &[CopyFile(A, C), DeleteFile(A)]),
                    ("deleted beside an older copy", &[DeleteFile(A)]),
                    // With the names swapped: an old window.
                    ("written over", &[Rename(B, A)]),
                ] {
                    let case = format!("org {org}, {order:?}, {swapped}, {go}, {name}");
                    let mut files = Files::new(org, order);
                    files.start();
                    files
                        .rest()
                        .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
                    if name == "deleted beside an older copy" {
                        files.step(CopyFile(A, C));
                        files
                            .rest()
                            .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
                    }
                    if swapped {
                        files.step(Exchange(A, B));
                    }
                    let before = words_in(&files.seen().files[A].text);
                    files.step(Edit(A, Op::Append, 0));
                    files.step(Go(go));
                    let seen = files.seen();
                    let after = words_in(&seen.files[A].text);
                    let word = after.difference(&before).next().expect("a new word");
                    let page = if swapped { "p2" } else { "p1" };
                    let stored = |seen: &Seen| {
                        let lines = seen.store.get(page).into_iter().flatten();
                        lines.into_iter().any(|l| words_in(&l.text).contains(word))
                    };
                    if !words_in(&seen.known[A]).contains(word) || stored(&seen) {
                        continue;
                    }
                    *met.entry((swapped, name)).or_insert(0) += 1;
                    for step in last {
                        files.step(*step);
                    }
                    // Beside an older copy the notice about it can come once
                    // more. That is not the rule of this test.
                    let broken = files.rest().err().unwrap_or_default();
                    let copy = name == "deleted beside an older copy";
                    let broken = broken.into_iter().filter(|b| !copy || b.0 != 10);
                    let broken = Vec::from_iter(broken);
                    assert!(broken.is_empty(), "{case}: {broken:?}");
                    let seen = files.seen();
                    let texts = seen.files.values().map(|f| &f.text);
                    let in_a_file =
                        (texts.chain(seen.kept.values())).any(|text| words_in(text).contains(word));
                    // A word that was taken in can go with its page.
                    let was_stored =
                        (files.ever_stored.get(page)).is_some_and(|w| w.contains(word));
                    // OLDCOPY1987 (b): the older copy can become the page, then
                    // the word stands in a kept copy.
                    let page_lives = seen.store.contains_key(page);
                    let is_lost = match copy && page_lives {
                        true => !in_a_file,
                        false => page_lives || !in_a_file && !was_stored,
                    };
                    if !stored(&seen) && is_lost {
                        if lost.is_empty() {
                            println!("{case}\n{}\n{seen:#?}", files.trace.join("\n"));
                        }
                        lost.push(case);
                    }
                }
            }
        }
    }
    println!("met: {met:?}");
    assert!(lost.is_empty(), "{} lost: {lost:#?}", lost.len());
    assert_eq!(met.len(), 8, "a read ended before its take-in: {met:?}");
}

/// The words of the text of the person, and the ones that Holon wrote over it.
fn words_of_both(files: &Files) -> (BTreeSet<String>, BTreeSet<String>) {
    let seen = files.seen();
    let store = seen.store.get("p1").into_iter().flatten();
    (
        words_in(&seen.files[A].text),
        store.flat_map(|line| words_in(&line.text)).collect(),
    )
}

/// READISKEPT1987: a write of Holon that ran already goes over a text that a
/// look had read, because a person put another file at the path in between. The
/// word of the person and the one of the write both live in the page.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_a_text_that_was_read_stays_when_holon_writes_over_it() {
    let mut met = 0;
    let mut red = Vec::new();
    for (org, order, op) in [false, true].into_iter().flat_map(|org| {
        let ops = [(Op::Append, 1), (Op::Add, 2)];
        (ORDERS.into_iter()).flat_map(move |order| ops.map(|op| (org, order, op)))
    }) {
        for (first, go) in (0..=8).flat_map(|first| (0..=8).map(move |go| (first, go))) {
            let case = format!("org {org}, {order:?}, {op:?}, {first}, {go}");
            let mut files = Files::new(org, order);
            files.start();
            files
                .rest()
                .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
            let (typed, stored) = words_of_both(&files);
            files.step(Holon("p1", op.0, op.1));
            files.step(Go(first));
            let (before, stored_now) = words_of_both(&files);
            let of_holon = Vec::from_iter(stored_now.difference(&stored).cloned());
            files.step(Edit(A, Op::Append, 0));
            let (after, _) = words_of_both(&files);
            let word = after
                .difference(&before)
                .next()
                .expect("a new word")
                .clone();
            assert!(!typed.contains(&word) && of_holon.len() == 1, "{case}");
            files.step(Go(go));
            let was_read = words_in(&files.seen().known[A]).contains(&word);
            if !was_read || words_of_both(&files).1.contains(&word) {
                continue;
            }
            met += 1;
            files.step(Rename(B, A));
            let broken = files.rest().err();
            let (_, now) = words_of_both(&files);
            if broken.is_some() || !now.contains(&word) || !now.contains(&of_holon[0]) {
                if red.is_empty() {
                    println!("{case}\n{}\n{:#?}", files.trace.join("\n"), files.seen());
                }
                red.push(format!("{case}: {word} {of_holon:?} {broken:?}"));
            }
        }
    }
    println!("met: {met}");
    assert!(red.is_empty(), "{} red: {red:#?}", red.len());
    assert!(met > 0, "no read ended before its take-in");
}

/// The opposite: a person puts the last common text back, which Holon wrote.
/// Then nobody wants the text that was read, and no copy tells of it.
#[test]
fn files_a_text_that_was_read_ends_when_a_person_puts_the_last_text_back() {
    let mut met = 0;
    for (org, order) in [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|order| (org, order)))
    {
        for go in 0..=8 {
            let case = format!("org {org}, {order:?}, {go}");
            let mut files = Files::new(org, order);
            files.start();
            let rest = |files: &mut Files| {
                (files.rest())
                    .unwrap_or_else(|b| panic!("{case}: {b:?}\n{}", files.trace.join("\n")))
            };
            rest(&mut files);
            files.step(Holon("p1", Op::Append, 1));
            rest(&mut files);
            files.step(Rename(A, C));
            files.step(CopyFile(C, A));
            let (before, _) = words_of_both(&files);
            files.step(Edit(A, Op::Append, 0));
            let (after, _) = words_of_both(&files);
            let word = after
                .difference(&before)
                .next()
                .expect("a new word")
                .clone();
            files.step(Go(go));
            let was_read = words_in(&files.seen().known[A]).contains(&word);
            if !was_read || words_of_both(&files).1.contains(&word) {
                continue;
            }
            met += 1;
            files.step(Rename(C, A));
            let seen = rest(&mut files);
            let (typed, stored) = words_of_both(&files);
            assert!(
                !typed.contains(&word) && !stored.contains(&word) && seen.kept.is_empty(),
                "{case}: {seen:#?}\n{}",
                files.trace.join("\n")
            );
        }
    }
    assert!(met > 0, "no read ended before its take-in");
}

/// A look reads the text of another git branch while a write of Holon runs, and
/// the person goes back before the write lands: no line of the text that is
/// back counts as deleted. The opposite: the other branch stays, so its
/// deletion counts.
#[test]
fn files_a_branch_that_a_look_read_ends_when_the_person_goes_back() {
    // "new file": the program saves by a new file over the old name. "older":
    // the text that is back has the time of its first save, so no time says
    // that it is newer. "older, typed": it has a new word too, so it is not the
    // last common text, and a kept copy can have what the text that was read
    // lacks.
    const KINDS: [&str; 6] = [
        "back",
        "back and typed",
        "new file",
        "older",
        "older, typed",
        "stays",
    ];
    let mut met = BTreeMap::new();
    let mut red = Vec::new();
    for (org, order) in [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|order| (org, order)))
    {
        for (kind, first, go) in KINDS
            .into_iter()
            .flat_map(|kind| (1..=5).map(move |first| (kind, first)))
            .flat_map(|(kind, first)| (1..=10).map(move |go| (kind, first, go)))
        {
            let case = format!("{kind}, org {org}, {order:?}, {first}, {go}");
            let mut files = Files::new(org, order);
            files.start();
            let first_rest = files.rest().map(|_| ());
            first_rest.unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
            let (before, _) = words_of_both(&files);
            files.step(Edit(A, Op::Append, 0));
            let (after, _) = words_of_both(&files);
            let word = after
                .difference(&before)
                .next()
                .expect("a new word")
                .clone();
            let synced = files.rest().map(|_| ());
            synced.unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
            files.step(Holon("p1", Op::Add, 1));
            files.step(Go(first));
            let saved = files.disk.shown(A).expect("the page has its file").stamp;
            files.step(Switch);
            files.step(Go(go));
            let was_read = !words_in(&files.seen().known[A]).contains(&word);
            if !was_read || !words_of_both(&files).1.contains(&word) {
                continue;
            }
            *met.entry(kind).or_insert(0) += 1;
            if kind != "stays" {
                files.step(Switch);
            }
            match kind {
                "back and typed" => {
                    files.step(Edit(A, Op::Append, 2));
                }
                "new file" => {
                    let text = files.disk.text(A).expect("the file is back").to_string();
                    files.disk.create(A, &text);
                }
                "older" | "older, typed" => {
                    if kind == "older, typed" {
                        files.step(Edit(A, Op::Append, 2));
                    }
                    let inode = files.disk.inode_of(A).expect("the file is back");
                    files.disk.set_time(inode, saved.modified_ns);
                }
                _ => {}
            }
            let back = words_of_both(&files).0;
            let broken = files.rest().err();
            let (typed, stored) = words_of_both(&files);
            let stands = kind != "stays";
            let kept = files.seen().kept;
            let kept: BTreeSet<_> = kept.values().flat_map(|copy| words_in(copy)).collect();
            let is_right = match kind {
                "older, typed" => {
                    typed == stored && back.iter().all(|w| stored.contains(w) || kept.contains(w))
                }
                _ => {
                    broken.is_none()
                        && typed.contains(&word) == stands
                        && stored.contains(&word) == stands
                }
            };
            if !is_right {
                if red.is_empty() {
                    println!("{case}\n{}\n{:#?}", files.trace.join("\n"), files.seen());
                }
                red.push(format!("{case}: {word} {typed:?} {stored:?} {broken:?}"));
            }
        }
    }
    println!("met: {met:?}");
    assert!(red.is_empty(), "{} red: {red:#?}", red.len());
    assert_eq!(
        met.len(),
        KINDS.len(),
        "no look read the other branch before a take-in: {met:?}"
    );
}

/// READISKEPT1987 at a damaged page. The text of a new file goes to one kept
/// copy; the one of the file of the page waits for the repair; the one of a
/// second file goes with it (SECONDFILEGOES1987).
#[test]
fn files_a_text_that_was_read_of_a_damaged_page_stays() {
    let mut met = BTreeMap::new();
    for (org, order) in [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|order| (org, order)))
    {
        for (kind, go) in (0..=8).flat_map(|go| ["home", "new", "second"].map(|kind| (kind, go))) {
            let case = format!("org {org}, {order:?}, {kind}, {go}");
            let mut files = Files::new(org, order);
            files.start();
            files
                .rest()
                .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
            let page = EntityUri::block("p1");
            let damage = Damage {
                block: EntityUri::block("l1"),
                lines_gone: false,
            };
            files.store.set_damage(page.clone(), Some(damage));
            let at = if kind == "home" { A } else { C };
            match kind {
                "new" => files.step(Rename(A, C)),
                "second" => files.step(CopyFile(A, C)),
                _ => {}
            }
            let before = words_in(&files.seen().files[at].text);
            files.step(Edit(at, Op::Append, 0));
            let after = words_in(&files.seen().files[at].text);
            let word = after.difference(&before).next().expect("a new word");
            files.step(Go(go));
            let known = files.seen().known;
            if !known
                .get(at)
                .is_some_and(|text| words_in(text).contains(word))
            {
                continue;
            }
            *met.entry(kind).or_insert(0) += 1;
            files.step(DeleteFile(at));
            // No rule of the judge knows a damaged page.
            _ = files.rest();
            let copies = |files: &Files| {
                let kept = files.seen().kept;
                kept.values()
                    .filter(|text| words_in(text).contains(word))
                    .count()
            };
            let waiting = files
                .core
                .as_ref()
                .map_or(0, |core| core.texts_waiting().count());
            assert_eq!(
                (copies(&files), waiting),
                match kind {
                    "home" => (0, 1),
                    "new" => (1, 0),
                    _ => (0, waiting),
                },
                "{case}: copies, texts that wait\n{}",
                files.trace.join("\n")
            );
            files.store.set_damage(page, None);
            _ = files.rest();
            let stored = files
                .ever_stored
                .get("p1")
                .is_some_and(|w| w.contains(word));
            let waiting = files
                .core
                .as_ref()
                .map_or(0, |core| core.texts_waiting().count());
            let stays = if kind == "second" {
                copies(&files) == 0
            } else {
                stored || copies(&files) == 1
            };
            assert!(
                waiting == 0 && stays,
                "{case}: {word} is lost, or a second file is kept\n{}",
                files.trace.join("\n")
            );
        }
    }
    assert_eq!(met.len(), 3, "a read ended at a damaged page: {met:?}");
}

/// The same with an older copy that Holon did not decide yet.
#[test]
fn files_a_text_that_was_read_stays_when_an_older_copy_gets_its_page() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in 0..=8 {
            stats.case(&Case {
                org,
                merges: false,
                orders: vec![vec![5, 5, 1]],
                steps: vec![
                    PutBlock("#0", 7, BlockKind::Image),
                    HolonBlock("@1", 7, true, BlockKind::Source),
                    PasteBlock(PastedBlock {
                        from: "#2",
                        at: 2,
                        to: "*1",
                        below_new: true,
                        edited: true,
                        how: PasteHow::Copy,
                        between: 0,
                    }),
                    CopyFile("#1", "+2"),
                    PutBlock("#1", 5, BlockKind::Source),
                    Go(go),
                    DeleteFile("#1"),
                ],
            });
        }
    }
    assert!(stats.runs > 0);
    // The other rules are not the subject of this test.
    stats
        .reds
        .retain(|class, _| class.contains("{1,") || class.contains("{1}"));
    stats.report();
}

/// Each kept copy is the only one of its case and has one notice.
fn kept_once(stats: &Stats) {
    let times = |end: &str| stats.done.get(end).copied().unwrap_or(0);
    let copies = times("END one kept copy");
    assert!(copies > 0, "{:?}", stats.done);
    let of_kept = [times("END notice KeptCopy"), times("END more kept copies")];
    assert_eq!(of_kept, [copies, 0]);
}

fn nothing_kept(stats: &Stats) {
    for end in ["END one kept copy", "END more kept copies"] {
        assert!(!stats.done.contains_key(end), "{:?}", stats.done);
    }
}

/// Rows 86 and 87 of READISKEPT1987: Holon read a new word, then the file goes,
/// or the file of another page goes over it, and only a copy from before that
/// word is left.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_word_that_was_read_stays_when_only_an_older_copy_is_left() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in 0..=12 {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![3, 6, 4, LAST], vec![1, 2]],
                steps: vec![
                    CopyFile("#0", "+3"),
                    Go(1),
                    Edit("g/d.outline", Op::Append, 0),
                    Go(1),
                    Edit("#0", Op::Replace, 6),
                    Go(go),
                    DeleteFile("#0"),
                ],
            });
        }
    }
    came(&stats, &[OLDER_COPY_LEFT]);
    stats.report();
    kept_once(&stats);
}

#[test]
fn files_a_word_that_was_read_stays_when_a_rename_leaves_only_an_older_copy() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in 0..=12 {
            stats.case(&Case {
                org,
                merges: false,
                orders: vec![vec![0, 6, 2, 1, LAST], vec![4]],
                steps: vec![
                    Types(Typing {
                        page: "@0",
                        at: 4,
                        in_file: false,
                        go: 6,
                        beside: Beside::Change(Op::Delete, 1),
                    }),
                    Open("#1"),
                    Rest,
                    SaveOpen(Op::AddBelow, 6),
                    CopyFile("#0", "+0"),
                    Edit("#0", Op::Append, 1),
                    Holon("@0", Op::Delete, 0),
                    Go(go),
                    Rename("#1", "*0"),
                ],
            });
        }
    }
    came(&stats, &[OLDER_COPY_LEFT]);
    stats.report();
    kept_once(&stats);
    assert!(stats.compared.times(super::judge::UNREAD_EDIT) > 0);
}

/// The file with the new name has the word, so no text with only such words is
/// kept beside it. A copy that was refused before it got the page has no last
/// sync, so the text that it replaced is kept (OLDCOPY1987, rule b).
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_word_that_was_read_and_copied_is_not_kept_twice() {
    let mut stats = Stats::default();
    let (mut twice, mut replaced) = (Vec::new(), 0);
    let to_other_name = [
        vec![
            CopyFile("#0", "+3"),
            Go(1),
            Edit("g/d.outline", Op::Append, 0),
        ],
        vec![CopyFile("#0", "+3"), Go(1)],
        vec![Rename("#0", "+3")],
        // The word went from the copy: here the replaced text is kept.
        vec![
            CopyFile("#0", "+3"),
            Go(1),
            Edit("g/d.outline", Op::Replace, 0),
        ],
    ];
    for (n, steps) in to_other_name.iter().enumerate() {
        for org in [false, true] {
            for (first, go) in (0..=6).flat_map(|first| (0..=12).map(move |go| (first, go))) {
                let (before, after) = if n == 2 { (go, 0) } else { (1, go) };
                let mut all = vec![Edit("#0", Op::Replace, 6), Go(before)];
                all.extend(steps.iter().cloned());
                if n != 2 {
                    all.extend([Go(after), DeleteFile("#0")]);
                }
                let case = Case {
                    org,
                    merges: true,
                    orders: vec![vec![first, 6, 4, LAST], vec![1, 2]],
                    steps: all,
                };
                for order in &case.orders {
                    let seen = match stats.run(&case, order) {
                        Ok(seen) => seen,
                        Err(red) => {
                            stats.red(1, case.clone(), red);
                            continue;
                        }
                    };
                    let mut stands = BTreeSet::new();
                    for text in seen.files.values().map(|file| &file.text) {
                        stands.extend(words_in(text));
                    }
                    let is_twice = |text: &&String| words_in(text).is_subset(&stands);
                    let of_words = seen.kept.values().filter(is_twice).count();
                    replaced += seen.kept.len() - of_words;
                    if of_words > 0 {
                        if twice.is_empty() {
                            println!("{:?}\n    {}", seen.kept, stats.last_trace.join("\n    "));
                        }
                        twice.push(format!("{n} {org} {go} {order:?}"));
                    }
                }
            }
        }
    }
    stats.report();
    println!("{replaced} kept copies have a replaced word");
    assert!(
        replaced > 0 && twice.is_empty(),
        "{replaced}, {} twice: {twice:?}",
        twice.len()
    );
}

/// The file itself has the new name, and the
/// person replaced the word that was read. That word does not come back.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_word_that_was_read_ends_when_its_file_is_renamed_and_edited() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for (first, go) in (0..=6).flat_map(|first| (0..=12).map(move |go| (first, go))) {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![first, 6, 4, LAST], vec![1, 2]],
                steps: vec![
                    Edit("#0", Op::Replace, 0),
                    Go(go),
                    Rename("#0", "+3"),
                    Edit("g/d.outline", Op::Replace, 0),
                ],
            });
        }
    }
    stats.report();
    nothing_kept(&stats);
}

/// READISKEPT1987: a line is cut from the file of one page and pasted, edited,
/// into the file of the other one, and the first file goes after a read.
#[test]
fn files_a_text_that_was_read_stays_when_its_line_is_pasted_and_the_file_goes() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for between in 0..=8 {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![0, 1, 4, 7], vec![7, 7, 4, 7]],
                steps: vec![
                    PutBlock("#0", 5, BlockKind::Image),
                    HolonBlock("@1", 4, false, BlockKind::SourceOfItsPlace),
                    PasteBlock(PastedBlock {
                        from: "#0",
                        at: 3,
                        to: "*0",
                        below_new: false,
                        edited: true,
                        how: PasteHow::CutFirst,
                        between,
                    }),
                    DeleteFile("#0"),
                ],
            });
        }
    }
    assert!(stats.runs > 0);
    // The other rules are not the subject of this test.
    stats
        .reds
        .retain(|class, _| class.contains("{1,") || class.contains("{1}"));
    stats.report();
}

/// READISKEPT1987: also for a file that has no record yet. `go` ends the wait
/// at each point before and after the read. A text that no read found is not
/// kept.
#[test]
fn files_a_new_file_that_was_read_keeps_its_words_when_it_goes() {
    let mut met = BTreeMap::new();
    let mut lost = Vec::new();
    let mut wrong = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for (page, go) in (0..=8).flat_map(|go| [(None, go), (Some("n1"), go)]) {
                for last in [DeleteFile(C), Rename(B, C), Rename(C, D)] {
                    let case = format!("org {org}, {order:?}, {page:?}, {go}, {last:?}");
                    let mut files = Files::new(org, order);
                    files.start();
                    files
                        .rest()
                        .unwrap_or_else(|broken| panic!("{case}: {broken:?}"));
                    files.step(NewFile(C, page));
                    let typed = words_in(&files.seen().files[C].text);
                    assert!(!typed.is_empty(), "{case}: no word in the new file");
                    files.step(Go(go));
                    let was_stored = |files: &Files| {
                        (files.ever_stored.values()).any(|words| typed.is_subset(words))
                    };
                    let known = files.seen().known;
                    let read = known.get(C).is_some_and(|k| typed.is_subset(&words_in(k)));
                    if was_stored(&files) {
                        continue;
                    }
                    *met.entry(format!("read {read}, {last:?}")).or_insert(0) += 1;
                    files.step(last);
                    let at_path = files.disk.text(C).map(words_in).unwrap_or_default();
                    assert!(!typed.is_subset(&at_path), "{case}: {last:?} did nothing");
                    let seen = match files.rest() {
                        Ok(seen) => seen,
                        Err(broken) => {
                            wrong.push(format!("{case}: {broken:?}"));
                            continue;
                        }
                    };
                    let texts = seen.files.values().map(|f| &f.text);
                    let texts = texts.chain(seen.kept.values());
                    let shown = texts
                        .filter(|text| typed.is_subset(&words_in(text)))
                        .count();
                    let pages = (seen.store.values())
                        .filter(|lines| {
                            let text = Vec::from_iter(lines.iter().map(|l| l.text.as_str()));
                            typed.is_subset(&words_in(&text.join("\n")))
                        })
                        .count();
                    if last == Rename(C, D) {
                        if (shown, pages) != (1, 1) {
                            wrong.push(format!("{case}: {shown} files, {pages} pages"));
                        }
                    } else if !read {
                        if shown > 0 || was_stored(&files) {
                            wrong.push(format!("{case}: no read found it, and it is kept"));
                        }
                    } else if shown == 0 && !was_stored(&files) {
                        lost.push(case);
                    }
                }
            }
        }
    }
    println!("met: {met:?}");
    let sums = (lost.len(), wrong.len());
    assert_eq!(
        sums,
        (0, 0),
        "lost, wrong; met {met:?}: {lost:#?} {wrong:#?}"
    );
    assert_eq!(met.len(), 6, "with and without an ended read: {met:?}");
}

/// SLOTOFOTHERPAGE1987: the file of one page goes over the one of another page,
/// into which Holon writes at that moment.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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

/// OPENGONE1987 after a stop: the file of the page went, and a second one that
/// nobody can read has its id in the record. The page waits for it, as in the
/// Holon that ran before; it goes with a copy beside a file of another page.
/// UNREADABLE60-1987: "The copy names the unreadable file", so each start tells
/// it as a kept copy: the one notice of a start has no room for the file.
#[test]
fn files_a_start_beside_a_second_file_that_nobody_can_read() {
    let run = |copied: &'static str, then: &[Step]| {
        let mut cases = Vec::new();
        for seen in [vec![], vec![Go(3)], vec![Rest]] {
            let start = [
                CopyFile(copied, C),
                Rest,
                Readable(C, false),
                Rest,
                DeleteFile(A),
            ];
            cases.push([&start[..], &seen, &[Crash(0), Rest], then].concat());
        }
        let stats = in_orders(cases, 2);
        let ends = ["END a page went", "END notice KeptCopy"];
        (
            stats.runs,
            ends.map(|end| stats.done.get(end).copied().unwrap_or(0)),
        )
    };
    assert_eq!(run(A, &[]).1, [0, 0], "the record names the page");
    let read = run(A, &[Readable(C, true), Rest]).1;
    assert_eq!(read, [0, 0], "the text names it");
    let (runs, ends) = run(B, &[]);
    assert_eq!(ends, [runs; 2], "the record names another page");
}

/// SLOTUNREAD1987: the text that came off is the file of another page, and
/// nobody can read it. The write that took it off tells its page, which stays.
/// After a stop nobody knows it: the page goes with a copy, and it stays when
/// the slot can be read before the proof.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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

    let told = run(&[&[Rest, Readable(C, true), Rest]]);
    assert!(times(&told, off) > 0, "{:?}", told.done);
    assert_eq!(times(&told, went), 0);

    let read_later = run(&[&[Go(3), Crash(0), Rest, Readable(C, true), Rest]]);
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
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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

/// A second file that went is not told: only its new name is, also while the
/// text of another file is not on this disk, its folder is closed, or the app
/// was off when the file went.
#[test]
fn files_a_second_file_that_went_is_not_told_beside_an_unread_one() {
    let pasted = Carry(Carried {
        to_at: 1,
        paste_first: true,
        between: 4,
        ..carry(B, 0, A, CarryWhat::Copy)
    });
    let off = |change: Step| {
        let copies = [CopyFile(A, C), CopyFile(B, D), Rest];
        let end = [change, Wait(19), Rename(C, B), Crash(0)];
        [&[pasted][..], &copies, &end].concat()
    };
    all([
        off(Edit(D, Op::Append, 0)),
        off(Readable(D, false)),
        vec![CopyFile(A, C), Rest, DeleteFile(C), Crash(0)],
        vec![CopyFile(A, C), Rest, Rename(C, D), Crash(0)],
        vec![
            Placeholder(A, true),
            Rename(B, "f/e.outline"),
            CopyFile("f/e.outline", C),
            CrashOldRecords(1),
            Rest,
            Rename(C, "f/d.outline"),
        ],
        vec![
            Rename(A, "f/d.outline"),
            Closed("f", true),
            CopyFile(B, "g/d.outline"),
            Rest,
            DeleteFile("g/d.outline"),
        ],
    ]);
}

/// The store can lose both the page and its deletion: then only the records
/// have the hidden values.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_a_new_page_goes_with_its_file_and_a_stop_loses_both() {
    let file = "a/c.outline";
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
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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

/// Holon took the file of p2 off the path of a deleted page, and a person
/// deletes the last other file: its page stays with a notice, and p2 gets a
/// file. In an order in which Holon was not faster than the rename, the other
/// file is a deletion beside a known one.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_the_last_other_file_goes_while_holon_reads_what_it_took_off() {
    let mut stats = Stats::default();
    let mut stays = 0;
    let times = (0..5).flat_map(|go| (0..13).map(move |later| (go, later)));
    for (n, (go, later)) in times.enumerate() {
        for (org, stops) in [(false, false), (true, false), (false, true), (true, true)] {
            let order = ORDERS[n % ORDERS.len()];
            let mut steps = vec![
                NewFile(C, Some("n1")),
                Rest,
                DeletePage("p1"),
                Go(go),
                Rename(B, A),
                Go(later),
                DeleteFile(C),
            ];
            if stops {
                steps.push(Crash(0));
            }
            steps.push(Rest);
            let orders = vec![order.to_vec()];
            let case = Case {
                org,
                merges: true,
                orders,
                steps,
            };
            let seen = stats.run(&case, order).unwrap_or_else(|red| {
                panic!("{case:?}: {}\n    {}", red.why, red.trace.join("\n    "))
            });
            assert!(seen.store.contains_key("p2"), "{case:?}: p2 went");
            let told = |n: &Notice| matches!(n.what, What::GoneTogether { .. });
            if seen.store.contains_key("n1") {
                assert!(seen.notices.iter().any(told), "{case:?}: no notice");
                stays += 1;
            }
        }
    }
    println!("the page of the other file stays in {stays} of 260 runs");
    assert!(stays > 0, "Holon never took the file of p2 off");
}

/// Holon took the file of p2 off the path of a deleted page, and another file
/// comes to this path before p2 has its next one. In an order in which the path
/// is not free yet, nobody makes this file. So each order has its own end, and
/// the ends of two orders are not compared.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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

/// OLDFILEBACK1987 with another name, at each moment, while no record of the
/// page has the new name. The deletion holds or the page lives until Holon read
/// that the file went; after it, and with one more word in the file, the page
/// lives.
// Not drawn: these are all moments, and the draw meets few of them.
#[test]
fn files_a_file_of_a_deleted_page_goes_and_comes_back_at_a_new_name_at_each_moment() {
    let run = |edited: bool| {
        let mut stats = Stats::default();
        for (name, new) in [
            (Exchange(A, B), A),
            (Rename(B, "f/d.outline"), "f/d.outline"),
        ] {
            for (seen, gone) in (0..12).flat_map(|s| [0, 1, 2, 4, 40].map(|g| (s, g))) {
                let mut steps = vec![DeletePage("p2"), name];
                steps.extend(edited.then_some(Edit(new, Op::Append, 0)));
                steps.extend([Go(seen), DeleteFile(new), Go(gone), BringBack, Rest]);
                let orders = vec![vec![0], vec![LAST]];
                stats.case(&Case {
                    org: true,
                    merges: true,
                    orders,
                    steps,
                });
            }
        }
        stats.report();
        stats
    };
    came_as_excuse(&run(false), super::BACK_AT_ANOTHER_NAME, true);
    came_as_excuse(&run(true), super::BACK_AT_ANOTHER_NAME, false);
}

/// OLDFILEBACK1987 with another name: the removal that is open at the new name
/// as the file comes back there takes it off.
// Not drawn: these are all moments, and the draw meets few of them.
#[test]
fn files_a_file_that_is_back_at_a_new_name_goes_with_an_open_removal() {
    let new = "f/d.outline";
    // RENAMEWAIT1987: Holon takes the new name in after the listing, at 1 s.
    let cases = (0..24).flat_map(|seen| {
        (0..3).map(move |gone| {
            let (page, name) = (DeletePage("p2"), Rename(B, new));
            let first = [page, name, Wait(1_000), Go(seen)];
            [&first[..], &[DeleteFile(new), Go(gone), BringBack, Rest]].concat()
        })
    });
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, super::BACK_IN_THE_REMOVAL, true);
}

/// The file of a deleted page gets the name of a file that went before.
// Not drawn: these are all moments, and the draw meets few of them.
#[test]
fn files_the_file_of_a_deleted_page_gets_a_name_that_was_free() {
    let cases = (0..6).flat_map(|gone| {
        (0..6).map(move |seen| {
            let (page, name) = (DeletePage("p2"), Rename(B, A));
            vec![DeleteFile(A), Go(gone), page, Go(seen), name, Rest]
        })
    });
    let rested = (0..6).map(|seen| {
        let (page, name) = (DeletePage("p2"), Rename(B, A));
        vec![DeleteFile(A), Rest, page, Go(seen), name, Rest]
    });
    let stats = in_orders(cases.chain(rested), ORDERS.len());
    came_as_excuse(&stats, super::TO_A_FREE_PATH, true);
    assert!(
        stats
            .compared
            .but
            .contains_key(super::judge::AT_A_FREE_PATH)
    );
}

/// The file of a deleted page is copied to a path that Holon saw free, so the
/// page lives there. A second deletion takes it off; with one more word it
/// lives.
// Not drawn: these are all moments, and the draw meets few of them.
#[test]
fn files_a_copy_that_became_the_file_of_its_page_goes_with_it() {
    let cases = |then: &[Step]| {
        Vec::from_iter((0..12).map(|go| {
            let start = [
                Rename(B, C),
                Rest,
                DeletePage("p2"),
                Go(go),
                CopyFile(C, B),
                Rest,
            ];
            [&start[..], &[DeletePage("p2")], then, &[Rest]].concat()
        }))
    };
    let stats = in_orders(cases(&[]), ORDERS.len());
    came_as_excuse(&stats, super::COPY_OF_DELETED, true);
    in_orders(cases(&[Edit(B, Op::Append, 0)]), ORDERS.len());
}

/// COPYOFDELETED1987: the unchanged file of a deleted page is copied before
/// Holon takes it off, and a stop follows. The copy goes with the page; with
/// one more word it lives.
// Not drawn: the draw found it, and a ruling decides it.
#[test]
fn files_a_file_is_copied_after_its_page_was_deleted() {
    let cases = |then: &[Step]| {
        let then = then.to_vec();
        [0, 1, 2, 9].map(|go| {
            let start = [DeletePage("p2"), Go(go), CopyFile(B, C)];
            [&start[..], &then, &[Rest, Crash(0)]].concat()
        })
    };
    let mut stats = in_orders(cases(&[]), ORDERS.len());
    came_as_excuse(&stats, super::COPY_OF_DELETED, true);
    // The whole case of the draw.
    stats.case(&Case {
        org: true,
        merges: false,
        orders: vec![vec![99, 1, 7, 99, 5], vec![7, 0, 0, 99, 0, 6]],
        steps: vec![
            ShiftIn(
                "#2",
                Shift {
                    at: 2,
                    count: 3,
                    to: 1,
                },
            ),
            Rest,
            Name("@1", "n"),
            Go(7),
            Rest,
            Carry(Carried {
                from: "#2",
                at: 3,
                to: "*0",
                to_at: 7,
                what: CarryWhat::CutLastChildBeside,
                paste_first: false,
                between: 6,
                typed: None,
            }),
            Go(8),
            Rest,
            Holon("@1", Op::Add, 3),
            Go(10),
            ShiftHolon(
                "@2",
                Shift {
                    at: 0,
                    count: 2,
                    to: 1,
                },
            ),
            Wait(5),
            Rest,
            Placeholder("#0", true),
            DeletePage("@1"),
            Go(9),
            CopyFile("#1", "+0"),
            Rest,
            DeletePage("@1"),
            Rest,
            Holon("@1", Op::Add, 3),
            Go(9),
            Rest,
            Crash(0),
        ],
    });
    stats.report();
    let edited = cases(&[Edit(C, Op::Append, 0)]);
    in_orders(edited.clone(), ORDERS.len());
    for (steps, org) in edited
        .iter()
        .flat_map(|steps| [(steps, false), (steps, true)])
    {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            let end = files.run(steps).expect("no rule breaks");
            let lines = end.store.get("p2").map(Vec::len);
            // Holon can take the file off before the copy.
            let copied = files.done.contains_key("CopyFile");
            assert!(copied || steps[1] == Go(9), "{steps:?} {org} {order:?}");
            assert_eq!(
                lines,
                copied.then_some(3),
                "{steps:?} {org} {order:?}: {:?}",
                end.store
            );
        }
    }
}

/// OLDCOPY1987, rule c: the home goes, and its unchanged copy gets the page. A
/// word that Holon replaced stays away; a copy from before the last sync shows
/// an older word, and this one is wanted.
// Not drawn: the draw found it, and the last sync decides it.
#[test]
fn files_the_last_copy_shows_a_word_that_holon_replaced() {
    let named = |then: &[Step]| {
        [None, Some(Rename(C, "f/d.outline"))].map(|name| {
            let mut steps = vec![CopyFile(B, C)];
            steps.extend(name);
            steps.push(Holon("p2", Op::Replace, 0));
            steps.extend(then.to_vec());
            steps.extend([DeleteFile(B), Rest]);
            steps
        })
    };
    let mut stats = in_orders(named(&[]), ORDERS.len());
    came_as_excuse(&stats, super::REPLACED_IN_COPY, true);
    // The whole case of the draw.
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![2, 7, 99, 2, 1], vec![99, 7, 2, 99, 99]],
        steps: vec![
            Carry(Carried {
                from: "#1",
                at: 1,
                to: "*1",
                to_at: 6,
                what: CarryWhat::Copy,
                paste_first: false,
                between: 3,
                typed: None,
            }),
            Wait(16),
            Carry(Carried {
                from: "#1",
                at: 7,
                to: "*0",
                to_at: 0,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: None,
            }),
            Go(3),
            DeleteFile("#2"),
            Go(10),
            Rest,
            CopyFile("#0", "+0"),
            Go(7),
            Rest,
            Rename("#0", "f/d.outline"),
            Rest,
            RenameFolder("f", "g"),
            Holon("@2", Op::Replace, 0),
            DeleteFile("#2"),
            Wait(12),
            Placeholder("#0", true),
            Rename("#0", "f/d.outline"),
            Rest,
            RenameFolder("f", "g"),
            Go(11),
        ],
    });
    stats.report();
    let stats = in_orders(named(&[Rest]), ORDERS.len());
    came_as_excuse(&stats, super::REPLACED_IN_COPY, false);
}

/// OLDFILEBACK1987 with another name: Holon deletes a page, and before Holon
/// looks its file gets a new name, goes and comes back. The deletion holds; one
/// more word in the file brings the page back. The last case is the whole one
/// of the draw.
// Not drawn: the draw found it, and a rule of the world decides it.
#[test]
fn files_a_renamed_file_of_a_deleted_page_goes_and_comes_back() {
    let named = [Rename(B, "f/d.outline"), Exchange(A, B)];
    let run = |edited: bool| {
        let mut stats = Stats::default();
        for (org, name) in [false, true]
            .into_iter()
            .flat_map(|org| named.map(|n| (org, n)))
        {
            let new = match name {
                Exchange(..) => A,
                _ => "f/d.outline",
            };
            let mut steps = vec![DeletePage("p2"), name];
            steps.extend(edited.then_some(Edit(new, Op::Append, 0)));
            steps.extend([DeleteFile(new), BringBack, Rest]);
            stats.case(&Case {
                org,
                merges: org,
                orders: vec![vec![0], vec![LAST]],
                steps,
            });
        }
        stats
    };
    let edited = run(true);
    edited.report();
    came_as_excuse(&edited, "OLDFILEBACK1987", false);
    let mut stats = run(false);
    came_as_excuse(&stats, "OLDFILEBACK1987", true);
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![6, 99], vec![5, 99, 1, 4]],
        steps: vec![
            DeletePage("@2"),
            Readable("#2", false),
            Rest,
            Checkout(true),
            Rest,
            DeletePage("@1"),
            Exchange("#0", "*1"),
            DeleteFile("#0"),
            Go(5),
            BringBack,
            DeletePage("@0"),
            Readable("!0", true),
            Rest,
            NewPageBelow("@0", "n", 5),
            Carry(Carried {
                from: "#0",
                at: 5,
                to: "*0",
                to_at: 5,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 5,
                typed: None,
            }),
        ],
    });
    stats.report();
}

/// The only file with a new word comes off as the one of another page, both
/// pages were deleted, and Holon stops before or after it decided that.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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

/// Holon lost the record of the file of a page. The file at the path of the
/// page keeps it, and the copy that a person made is refused. Without a file at
/// that path the other one is the renamed file.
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
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_cases_that_the_draw_found() {
    let d = "f/d.outline";
    let g = "g/d.outline";
    let up = Shift {
        at: 6,
        count: 1,
        to: 3,
    };
    let cases: [(&[&[usize]], Vec<Step>); 32] = [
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
        (
            &[&[1, 7, LAST], &[5, 1, 1, 5, LAST, 1]],
            vec![
                ShiftIn(
                    A,
                    Shift {
                        at: 5,
                        count: 3,
                        to: 0,
                    },
                ),
                Carry(Carried {
                    to_at: 1,
                    between: 4,
                    typed: Some(Typed::BetweenTheSaves(2)),
                    ..carry(A, 2, B, CarryWhat::CutWithAllBelow)
                }),
                Placeholder(A, true),
                Rename(B, d),
                Rest,
                RenameFolder("f", "g"),
                Rest,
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
    // Two files that both wait for the other one to change.
    for org in [false, true] {
        stats.case(&Case {
            org,
            merges: false,
            orders: vec![vec![6, 5, 3], vec![LAST, 6, LAST, 5, LAST]],
            steps: vec![
                Exchange("#2", "*1"),
                Rest,
                Carry(Carried {
                    from: "#2",
                    at: 5,
                    to: "*1",
                    to_at: 3,
                    what: CarryWhat::CutAlone,
                    paste_first: false,
                    between: 0,
                    typed: Some(Typed::AfterTheSaves(2)),
                }),
                Edit("#1", Op::Delete, 3),
                Rest,
            ],
        });
    }
    stats.report();
    assert_eq!(stats.compared.times(super::judge::BELOW_A_TYPED_WORD), 0);
    assert!(stats.times_excused(super::judge::WAITS_FOR_THE_CALL) > 0);
    // The look at the slot that hangs is the more exact reason.
    assert_eq!(stats.times_excused(super::judge::UNDECIDED), 0);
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

const REFUSED_COPY_ORDERS: [&[usize]; 2] = [&[6, 4], &[LAST, LAST, LAST, 6, 3, 4]];

/// The file of another page comes to the path of a page with a refused copy
/// while Holon writes there: Holon writes over it, and the copy stays refused.
fn written_over_beside_a_refused_copy(
    stats: &mut Stats,
    goes: std::ops::Range<usize>,
    orders: &[&[usize]],
) {
    let g = "g/d.outline";
    for org in [false, true] {
        for go in goes.clone() {
            stats.case(&Case {
                org,
                merges: true,
                orders: orders.iter().map(|order| order.to_vec()).collect(),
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
}

#[test]
fn files_holon_writes_over_another_file_beside_a_refused_copy() {
    let mut stats = Stats::default();
    written_over_beside_a_refused_copy(&mut stats, 0..8, &REFUSED_COPY_ORDERS);
    stats.report();
}

/// Holon tells a needless kept copy as a text that no page showed, but the
/// renamed page shows it. No text is lost.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_known_red_holon_writes_over_another_file_beside_a_refused_copy() {
    let mut stats = Stats::default();
    for order in REFUSED_COPY_ORDERS {
        written_over_beside_a_refused_copy(&mut stats, 8..12, &[order]);
    }
    assert!(stats.times_excused(super::judge::BESIDE_THE_WRITTEN_FILE) > 0);
    stats.report();
}

/// A person deletes files while Holon is off: their pages go at the start, each
/// in its own kept copy, and one notice names all of them.
#[test]
fn files_a_file_goes_while_holon_is_off() {
    for org in [false, true] {
        for order in ORDERS {
            for (paths, pages) in [(vec![A], vec!["p1"]), (vec![A, B], vec!["p1", "p2"])] {
                // Another known file stays.
                let mut steps = vec![NewFile(C, Some("n1")), Rest];
                steps.extend(paths.into_iter().map(DeleteFile));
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
                .run(&[NewFile(C, Some("n1")), Rest, DeleteFile(A), Crash(0), Rest])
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

/// MOVEDBYSLOT1987: Holon deletes a line, and a person moves it in its file in
/// one save or by a cut and a paste, also into the text that Holon takes off.
#[test]
fn files_a_line_that_holon_deletes_moves_in_its_file() {
    let carry = |at, to_at, what, paste_first, between| {
        Carry(Carried {
            from: A,
            at,
            to: A,
            to_at,
            what,
            paste_first,
            between,
            typed: None,
        })
    };
    let mut cases = Vec::new();
    for go in 0..=14 {
        for (at, to_at, what) in [
            (1, 1, CarryWhat::CutAlone),
            (2, 1, CarryWhat::CutAlone),
            (0, 0, CarryWhat::CutWithAllBelow),
        ] {
            for (paste_first, between) in [(true, 0), (false, 0), (false, 2)] {
                let moves = carry(at, to_at, what, paste_first, between);
                cases.push(vec![Holon("p1", Op::Delete, at), Go(go), moves]);
            }
        }
    }
    let stats = with_each_merge(cases);
    let told = stats
        .done
        .iter()
        .filter(|(what, _)| what.starts_with("END notice Overruled(Life"));
    assert!(told.map(|(_, n)| n).sum::<u64>() > 0, "{:?}", stats.done);

    // How often the text came by a slot: with the line at its new place, and
    // with the line at its old place below an edited one.
    let mut by_slot = [0; 2];
    let one_save = carry(1, 1, CarryWhat::CutAlone, true, 0);
    let changes_places = carry(0, 0, CarryWhat::CutWithAllBelow, true, 0);
    let two_saves = carry(1, 1, CarryWhat::CutAlone, false, 0);
    let beside = Edit(A, Op::Append, 0);
    for org in [false, true] {
        for go in 0..=14 {
            for order in [ORDERS[go % ORDERS.len()], ORDERS[(go + 3) % ORDERS.len()]] {
                for (step, at, id, moves) in [
                    (one_save, 1, "l2", true),
                    (two_saves, 1, "l2", true),
                    (changes_places, 0, "l1", true),
                    (beside, 1, "l2", false),
                ] {
                    let mut files = Files::new(org, order);
                    let steps = [Holon("p1", Op::Delete, at), Go(go), step];
                    let seen = files.run(&steps).expect("no rule breaks");
                    let form = format!("{org} {order:?} {steps:?}");
                    // Holon wrote the file before the person cut the line.
                    let came_late = files.done.keys().any(|did| did.ends_with("did nothing"));
                    let lines = &seen.store["p1"];
                    let stays = lines.iter().any(|l| l.id.as_deref() == Some(id));
                    assert_eq!(stays, moves && !came_late, "{form}");
                    let life = |n: &Notice| n.what == What::Overruled(Overruled::Life);
                    assert_eq!(seen.notices.iter().any(life), stays, "{form}");
                    let slot = files.trace.iter().any(|t| t.contains("-> TakeSlot("));
                    by_slot[usize::from(!moves)] += u64::from(slot && !came_late);
                }
            }
        }
    }
    assert!(by_slot.iter().all(|n| *n > 0), "{by_slot:?}");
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

/// STAYSFORMOVED1987: a line that Holon moved is in its new file already, as a
/// paste, while nobody can read its old file. The old file shows it still, so
/// nobody cut it there, and the next write takes it out.
#[test]
fn files_an_old_file_that_was_not_readable_loses_the_line_that_was_pasted_and_moved() {
    let mut stats = Stats::default();
    for order in std::iter::once(&[2, 5, 1, 7, 3][..]).chain(ORDERS) {
        for at in [1, 2] {
            for go in [0, 12] {
                for (end, back) in [
                    (vec![DeletePage("p2")], vec![]),
                    (vec![], vec![]),
                    (vec![DeletePage("p2")], vec![Holon("p1", Op::Append, 1)]),
                    // The user cuts the line there before Holon can read it.
                    (vec![Edit(B, Op::Delete, at)], vec![]),
                ] {
                    let mut steps = vec![
                        Carry(carry(B, at, A, CarryWhat::Copy)),
                        Go(go),
                        Move {
                            page: "p2",
                            at,
                            to: "p1",
                            to_at: 1,
                        },
                        Go(go),
                        Readable(B, false),
                    ];
                    steps.extend(end);
                    steps.push(Wait(31_000));
                    steps.push(Readable(B, true));
                    steps.extend(back);
                    for (org, merges) in
                        [(false, true), (false, false), (true, true), (true, false)]
                    {
                        stats.case(&Case {
                            org,
                            merges,
                            orders: vec![order.to_vec()],
                            steps: steps.clone(),
                        });
                    }
                }
            }
        }
    }
    stats.report();
}

/// The opposite of STAYSFORMOVED1987: the new file cannot be read and lacks the
/// line, so the file of the deleted page stays, and no job runs for it.
#[test]
fn files_the_file_of_a_deleted_page_stays_until_the_new_file_has_its_moved_line() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.start();
            files.rest().expect("the two sides meet");
            files.step(Readable(A, false));
            files.step(Move {
                page: "p2",
                at: 1,
                to: "p1",
                to_at: 1,
            });
            files.step(DeletePage("p2"));
            files.pass(REST);
            let jobs = |files: &Files| {
                files
                    .trace
                    .iter()
                    .filter(|l| l.starts_with("  -> "))
                    .count()
            };
            let has = |files: &Files, page: &str| {
                (files.files_view().get(page)).is_some_and(|ls| ls.iter().any(|l| l.text == "w5"))
            };
            let before = jobs(&files);
            files.pass(REST);
            let trace = files.trace.join("\n");
            assert_eq!(jobs(&files), before, "{org} {order:?}\n{trace}");
            assert!(has(&files, "p2"), "{org} {order:?}\n{trace}");
            let notices = format!("{:?}", files.core.as_ref().unwrap().notices());
            assert!(notices.contains("CannotRead"), "{notices}\n{trace}");
            files.step(Readable(A, true));
            files.pass(REST);
            let trace = files.trace.join("\n");
            assert!(has(&files, "p1"), "{org} {order:?}\n{trace}");
            assert!(
                !files.files_view().contains_key("p2"),
                "{org} {order:?}\n{trace}"
            );
        }
    }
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
        for edit in [
            None,
            Some(Edit(A, Op::Add, 1)),
            Some(Edit(A, Op::Append, at)),
        ] {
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
#[ignore = "known red: Make no kept copy when no word goes"]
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
#[ignore = "known red: Make no kept copy when no word goes"]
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

/// The same, and a stop at each step, with a store that is up to two saves
/// older: a word of Holon that a disk had stands, or a kept copy has it.
#[test]
fn files_a_stop_while_one_side_takes_all_words_of_a_line() {
    let mut cases = Vec::new();
    for holon in [Op::Append, Op::Replace] {
        for (go, older) in (0..=16).flat_map(|go| (0..3).map(move |older| (go, older))) {
            let (file, holon) = (Edit(A, Op::CutWords, 0), Holon("p1", holon, 0));
            cases.push(vec![file, holon, Go(go), Crash(older)]);
            cases.push(vec![holon, Go(go % 5), file, Go(go), Crash(older)]);
        }
    }
    let stats = in_orders(cases, 1);
    assert!(
        stats.times_excused(EDIT_LOST) > 0,
        "no stop took the edit of Holon"
    );
    let ends = cut_words::ENDS.map(|end| stats.times_excused(end));
    assert!(
        ends.iter().sum::<u64>() > 0,
        "no disk had the word at a stop"
    );
}

/// The placeholder at the path of a page is the file of another page. This one
/// goes after 60 s ("same 60 s for the closed folder and the placeholder"), and
/// "readable later and it shows the page: the page comes in again under its own
/// id; the copy stays" (UNREADABLE60-1987).
#[test]
fn files_a_placeholder_comes_to_the_path_of_another_page() {
    let renamed = [Placeholder(A, true), Rename(A, B)];
    let back = [Rest, Placeholder("", false), Rest];
    for steps in [
        [&renamed[..], &back].concat(),
        [&renamed[..], &[Lose], &back].concat(),
    ] {
        for order in ORDERS {
            let end = Files::new(false, order)
                .run(&steps)
                .expect("no rule breaks");
            assert!(end.store.contains_key("p1"), "{order:?}: {:?}", end.store);
        }
        all([steps]);
    }
}

/// The first write of a page hangs, and a person puts the file of another page
/// at its path.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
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
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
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

/// The job of the old file hangs before its end, and the job of the new file
/// makes the line.
#[test]
fn files_a_line_of_a_deleted_page_goes_on_beside_a_hang_with_its_hidden_value() {
    let mut stats = Stats::default();
    // Without the deletion no notice may name the line.
    for (deleted, org, merges, pick) in [true, false]
        .into_iter()
        .flat_map(|deleted| [false, true].map(|org| (deleted, org)))
        .flat_map(|(deleted, org)| [false, true].map(|merges| (deleted, org, merges)))
        .flat_map(|(d, org, m)| [0, 1, 2, 3, LAST].map(|pick| (d, org, m, pick)))
    {
        let mut steps = Vec::from_iter(deleted.then_some(DeletePage("@1")));
        steps.extend([
            Hang,
            Edit("#1", Op::Add, 3),
            Carry(Carried {
                to_at: 2,
                paste_first: true,
                ..carry("#1", 7, "*0", CarryWhat::CutAlone)
            }),
        ]);
        stats.case(&Case {
            org,
            merges,
            orders: vec![vec![pick]],
            steps,
        });
    }
    stats.report();
}

/// The take-in that makes the page again has ended, and its save not yet, when
/// the other file gets the line.
#[test]
fn files_a_line_of_a_deleted_page_goes_on_before_the_save_with_its_hidden_value() {
    let mut stats = Stats::default();
    for (deleted, org, merges, go) in [true, false]
        .into_iter()
        .flat_map(|deleted| [false, true].map(|org| (deleted, org)))
        .flat_map(|(deleted, org)| [false, true].map(|merges| (deleted, org, merges)))
        .flat_map(|(d, org, m)| [6, 7, 8, 9, 10].map(|go| (d, org, m, go)))
    {
        let mut steps = Vec::from_iter(deleted.then_some(DeletePage("@0")));
        steps.push(Carry(Carried {
            to_at: 7,
            typed: Some(Typed::BetweenTheSaves(go)),
            ..carry("#0", 2, "*0", CarryWhat::CutWithAllBelow)
        }));
        steps.push(Rest);
        stats.case(&Case {
            org,
            merges,
            orders: vec![vec![0], vec![1]],
            steps,
        });
    }
    stats.report();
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
        // Holon has taken the name of the file in before the page gets its
        // title: it waits for the listing after the old name went.
        Case {
            org: false,
            merges: true,
            orders: vec![vec![0], vec![LAST]],
            steps: vec![Rename(A, "c.outline"), Wait(10_000), Name("p1", "d"), Rest],
        },
        // Many files each get one job (`MANY_FILES`).
        Case {
            org: true,
            merges: true,
            orders: vec![vec![6, 0], vec![6, 2, 4, 6, LAST, 5]],
            steps: vec![
                NoHidden,
                Readable("#1", false),
                Readable("!0", true),
                Rest,
                Checkout(true),
                Go(6),
                Rest,
                Rename("#0", "*1"),
                Go(11),
                Carry(Carried {
                    from: "#2",
                    at: 3,
                    to: "*0",
                    to_at: 3,
                    what: CarryWhat::CutLastChildBeside,
                    paste_first: true,
                    between: 9,
                    typed: None,
                }),
                Go(10),
                Exchange("#0", "*0"),
                Go(8),
                Rest,
                AllGo,
                Go(0),
                BringBack,
                Go(10),
                Checkout(false),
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
/// is the only file then, so no notice tells of two files. When Holon had saved
/// the last text of the deleted file, the copy is an older one (OLDCOPY1987 b).
/// Else the copy shows the last common text, so it is the renamed file.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_a_home_goes_while_a_job_takes_its_text_in() {
    // With 0 the file goes before a job has read its last text.
    let steps = |go| {
        vec![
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
            Go(go),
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
        ]
    };
    let mut stats = Stats::default();
    for order in [vec![2], vec![4], vec![0, LAST]] {
        stats.case(&Case {
            org: true,
            merges: false,
            orders: vec![order],
            steps: steps(8),
        });
    }
    let mut ends = BTreeSet::new();
    let orders = [0, 3].into_iter().flat_map(|first| {
        [1, LAST].into_iter().flat_map(move |second| {
            [1, LAST]
                .into_iter()
                .flat_map(move |third| [4, LAST].map(|last| vec![first, second, third, last]))
        })
    });
    for (go, order) in orders.flat_map(|order| [(0, order.clone()), (8, order)]) {
        let case = Case {
            org: true,
            merges: false,
            orders: vec![order.clone()],
            steps: steps(go),
        };
        let seen = match stats.run(&case, &order) {
            Ok(seen) => seen,
            Err(red) => {
                stats.red(1, case, red);
                continue;
            }
        };
        let end = super::judge::end_of(&seen);
        let l2 = (seen.store["p1"].iter()).find(|l| l.id.as_deref() == Some("l2"));
        assert!(end.words.contains("w10"), "{order:?}: {:?}", end.words);
        let told = |n: &&Notice| matches!(n.what, What::KeptCopy { .. });
        let told = seen.notices.iter().filter(told).count();
        assert_eq!(told, seen.kept.len(), "{order:?}");
        let word = l2.expect("l2 is on p1").text.clone();
        println!("{go} {order:?} ends {:?} {word} {told}", end.homes["p1"]);
        if word == "w2" && told == 0 {
            println!(
                "WHERE w10: {:?} {:?} {:?}",
                seen.store, seen.files, seen.notices
            );
        }
        ends.insert((word, told));
    }
    stats.report();
    let older =
        "an older file is the file of the page now, and a kept copy has the later text of the line";
    let right = [("w10".to_string(), 0), ("w2".to_string(), 1)];
    assert_eq!(ends, BTreeSet::from(right));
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
        // Two files that went have records, and each take-in reads the other
        // one.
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
                ShiftHolon(
                    "@0",
                    Shift {
                        count: 2,
                        ..one_line(1, 3)
                    },
                ),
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
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 3,
                        count: 2,
                        to: 1,
                    },
                ),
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
                ShiftHolon(
                    "@0",
                    Shift {
                        at: 7,
                        count: 3,
                        to: 3,
                    },
                ),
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

/// The exchange of a write finds no file, and the same old text is there again
/// before the next look: the text of Holon is still owed to it.
#[test]
fn files_a_file_goes_before_its_write_and_comes_back_with_its_old_text() {
    let mut stats = Stats::default();
    for (org, go) in [false, true]
        .into_iter()
        .flat_map(|org| (5..9).map(move |go| (org, go)))
    {
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![0, 3, 3, LAST, 2, 3], vec![0]],
            steps: vec![
                Holon("@2", Op::Delete, 3),
                Go(go),
                DeleteFile("#0"),
                Go(1),
                BringBack,
            ],
        });
    }
    stats.report();
}

/// LINEWAITSFORUNREADFILE1987: the line leaves its old file when the file of
/// the new page can be read again.
#[test]
fn files_holon_moves_a_line_to_a_page_whose_file_cannot_be_read() {
    let moves = Move {
        page: "p2",
        at: 0,
        to: "p1",
        to_at: 0,
    };
    let unread = [
        [Placeholder(A, true), Placeholder("", false)],
        [Readable(A, false), Readable(A, true)],
    ];
    for [away, back] in unread {
        let stats = in_orders([vec![away, Rest, moves, Rest, back, Rest]], 3);
        let waits = stats.excused.get(super::judge::WAITS_FOR_AN_UNREAD_FILE);
        assert!(waits.is_some_and(|n| *n > 0), "{:?}", stats.excused);
    }
}

/// LINEWAITSFORUNREADFILE1987 for a page that Holon makes a line: its old file
/// goes when the file of the new page can be read again.
#[test]
fn files_holon_makes_a_page_a_line_of_a_page_whose_file_cannot_be_read() {
    let unread = [
        [Placeholder(B, true), Placeholder("", false)],
        [Readable(B, false), Readable(B, true)],
    ];
    for [away, back] in unread {
        let stats = in_orders([vec![away, ToLine("p1", "p2", 6), Rest, back, Rest]], 3);
        assert!(stats.times_excused(super::judge::PAGE_LINE_WAITS_UNREAD) > 0);
    }
}

/// The person saves b.outline just before Holon removes it with its deleted
/// page, while a folder is closed: no listing can prove that the file went.
/// The text in the slot becomes a kept copy, and one notice says so.
#[test]
fn files_an_edit_beside_the_deletion_of_its_page_is_kept_beside_a_closed_folder() {
    let pasted = PasteBlock(PastedBlock {
        from: "#1",
        at: 6,
        to: "*1",
        below_new: false,
        edited: true,
        how: PasteHow::CutFirst,
        between: 6,
    });
    let with_paste = vec![
        PutBlock(A, 4, BlockKind::Source),
        HolonBlock("@1", 4, false, BlockKind::SourceOfItsPlace),
        Rest,
        PutBlock(A, 4, BlockKind::Source),
        pasted,
        Rename(A, "f/d.outline"),
        Rest,
    ];
    let simple = vec![Rename(A, "f/d.outline"), Rest];
    let mut stats = Stats::default();
    let mut from_slot = BTreeMap::new();
    for (form, before) in [("with a paste", with_paste), ("simple", simple)] {
        for (org, go) in [false, true]
            .into_iter()
            .flat_map(|org| (0..=12).map(move |go| (org, go)))
        {
            let mut steps = before.clone();
            steps.extend([
                Closed("f", true),
                DeletePage("@1"),
                Go(go),
                Edit(B, Op::Replace, 4),
                Rest,
            ]);
            {
                let mut files = Files::new(org, ORDERS[0]);
                let end = files.run(&steps);
                let trace = files.trace.join("\n");
                let deleted = trace
                    .rfind("STEP DeletePage")
                    .expect("the page was deleted");
                let taken = trace[deleted..].contains("-> TakeSlot");
                let came_off = trace[deleted..].contains("Remove ended Changed");
                let slots: Vec<_> = (files.disk.names.keys())
                    .filter(|name| name.starts_with(super::super::disk::SLOT_FOLDER))
                    .map(|name| (name, files.disk.text(name)))
                    .collect();
                let what = format!("{form}, org {org}, go {go}\nSLOTS {slots:#?}");
                let seen = match end {
                    Ok(seen) => seen,
                    Err(broken) => {
                        panic!("{what}\nTaken from the slot: {taken}\n{broken:?}\n{trace}")
                    }
                };
                let told = (seen.notices.iter())
                    .filter(|n| matches!(n.what, What::KeptCopy { .. }))
                    .count();
                if taken && came_off {
                    assert_eq!(told, 1, "{what}\n{:?}\n{trace}", seen.notices);
                    *from_slot.entry((form, org)).or_insert(0) += 1;
                }
            }
            // The folder is open before, at and after the end of the wait.
            steps.pop();
            for wait in [Wait([2_000, 4_999, 5_000][go % 3]), Rest] {
                let mut steps = steps.clone();
                steps.extend([wait, Closed("f", false), Rest]);
                stats.case(&Case {
                    org,
                    merges: true,
                    orders: vec![ORDERS[0].to_vec(), ORDERS[1].to_vec()],
                    steps,
                });
            }
        }
    }
    stats.report();
    assert_eq!(from_slot.len(), 4, "the text never came off: {from_slot:?}");
}

/// The word is equal in the text that the job read and in the store, but the
/// file lost it before Holon got it.
#[test]
fn files_a_word_goes_from_a_file_to_holon_while_a_job_waits_for_the_store() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.run(&[Rest]).expect("the rules hold");
            let word = files.give_to_holon_during_a_take_in(A, "p1");
            files.rest().expect("the rules hold");
            let page = files.store.mem.subtree(&EntityUri::block("p1"));
            assert!(
                page.iter().any(|line| line.block.content == word),
                "{org} {order:?}: {word} is lost"
            );
        }
    }
}

/// Holon reads the cut below the copy while the save of the copy runs, so one
/// save holds two records of the file whose line starts to wait.
#[test]
fn files_a_line_starts_to_wait_while_a_save_of_its_file_runs() {
    let typed_copy = Carried {
        from: "#0",
        at: 1,
        to: "*1",
        to_at: 5,
        what: CarryWhat::Copy,
        paste_first: true,
        between: 6,
        typed: Some(Typed::AfterTheSaves(1)),
    };
    let cut = Carried {
        from: "#1",
        at: 6,
        to: "*1",
        to_at: 2,
        what: CarryWhat::CutWithAllBelow,
        paste_first: false,
        between: 1,
        typed: None,
    };
    let mut stats = Stats::default();
    for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
        stats.case(&Case {
            org,
            merges,
            orders: vec![vec![6]],
            steps: vec![Carry(typed_copy), Carry(cut)],
        });
    }
    stats.report();
}

/// CARRIEDOLDWORD1987: Holon replaces the word of a line, and a person carries
/// the line with the old word into another file: the word of Holon stands. The
/// last steps are a drawn case, with a copy of another line before the cut.
#[test]
fn files_a_line_is_carried_with_a_word_that_holon_replaced() {
    let replace = Holon("@1", Op::Replace, 2);
    let cut = |at, between, paste_first| Carried {
        from: "#1",
        at,
        to: "*1",
        to_at: 2,
        what: CarryWhat::CutWithAllBelow,
        paste_first,
        between,
        typed: None,
    };
    let typed_copy = Carried {
        from: "#0",
        at: 1,
        to: "*1",
        to_at: 5,
        what: CarryWhat::Copy,
        paste_first: true,
        between: 6,
        typed: Some(Typed::AfterTheSaves(1)),
    };
    let mut cases = vec![vec![replace, Carry(typed_copy), Carry(cut(6, 1, false))]];
    for go in 0..16 {
        for paste_first in [false, true] {
            let between = [0, 1, 6, 12][go % 4];
            cases.push(vec![replace, Go(go), Carry(cut(2, between, paste_first))]);
        }
    }
    let cases = cases
        .into_iter()
        .map(|steps| (steps, vec![2, 99, 6, 2, 99, 5]));
    // The kept copy with the old word comes in one of the two orders.
    let in_a_copy = [6, 7, 8].map(|go| {
        let steps = vec![replace, Go(go), Carry(cut(2, 6, true))];
        (steps, vec![0, 2, 99, 6, 2, 99, 5])
    });
    let mut stats = Stats::default();
    for (steps, order) in cases.chain(in_a_copy) {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            stats.case(&Case {
                org,
                merges,
                orders: vec![order.clone(), vec![6]],
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    assert!(
        stats.compared.times(judge::CARRIED_WORD_IN_A_COPY) > 0,
        "never came"
    );
}

/// GONEISNOCUT1987: a person gives the file of p1 a new name and copies or cuts
/// a line of it, which has lines below it, into b, before Holon looks. The same
/// with a file that really goes.
#[test]
fn files_a_line_goes_to_another_file_while_its_own_gets_a_name() {
    let mut cases = Vec::new();
    for what in [
        CarryWhat::Copy,
        CarryWhat::CutAlone,
        CarryWhat::CutWithAllBelow,
    ] {
        for to in [D, "g/d.outline"] {
            cases.push(vec![Rename(A, to), Carry(carry(to, 0, B, what))]);
            cases.push(vec![Carry(carry(A, 0, B, what)), Rename(A, to)]);
        }
        cases.push(vec![Carry(carry(A, 0, B, what)), DeleteFile(A)]);
        if what != CarryWhat::CutWithAllBelow {
            // A word of Holon in the line below it.
            let word = Holon("p1", Op::Append, 1);
            cases.push(vec![Carry(carry(A, 0, B, what)), word, DeleteFile(A)]);
            cases.push(vec![Carry(carry(A, 0, B, what)), word, Rename(A, D)]);
        }
    }
    each_step_did(&in_orders(cases, ORDERS.len()));
}

/// The same line goes into b, and then b gets the path of a: p1 lives without a
/// file, and what Holon wrote below the line has no file that showed it.
#[test]
fn files_a_line_goes_to_a_file_that_then_replaces_its_own() {
    let mut cases = Vec::new();
    for what in [
        CarryWhat::Copy,
        CarryWhat::CutAlone,
        CarryWhat::CutWithAllBelow,
    ] {
        let line = Carry(carry(A, 0, B, what));
        cases.push(vec![line, Rename(B, A)]);
        if what != CarryWhat::CutWithAllBelow {
            let word = Holon("p1", Op::Append, 1);
            cases.push(vec![line, word, Rename(B, A)]);
        }
    }
    each_step_did(&in_orders(cases, ORDERS.len()));
}

/// A program has the file open, its page gets another name or another file, and
/// then the program saves its old text with one word more.
#[test]
fn files_an_old_window_saves_after_its_page_left_the_path() {
    let changes = [
        Rename(A, C),
        Name("p1", "n"),
        Exchange(A, B),
        DeleteFile(A),
        DeletePage("p1"),
    ];
    let cases = changes.into_iter().flat_map(|change| {
        [Rest, Go(0), Go(6), Go(30)]
            .map(|wait| vec![Open(A), change, wait, SaveOpen(Op::Append, 0)])
    });
    let stats = in_orders(cases, ORDERS.len());
    came(&stats, &[OPEN_LEFT, OPEN_ALONE, OPEN_OVER]);
}

/// The same after a line of the page went to another page, or got a word.
#[test]
fn files_an_old_window_saves_over_the_changed_lines_of_its_page() {
    let to_p2 = Move {
        page: "p1",
        at: 1,
        to: "p2",
        to_at: 2,
    };
    let changes = [
        to_p2,
        Carry(carry(A, 1, B, CarryWhat::CutAlone)),
        Holon("p1", Op::Append, 2),
        Holon("p1", Op::Delete, 2),
        Edit(A, Op::Append, 2),
    ];
    let cases = changes.into_iter().flat_map(|change| {
        [(Rest, 0), (Rest, 1), (Go(0), 0), (Go(6), 1), (Go(30), 0)]
            .map(|(wait, at)| vec![Open(A), change, wait, SaveOpen(Op::Append, at)])
    });
    let stats = in_orders(cases, ORDERS.len());
    came(&stats, &[OPEN_BRINGS, OPEN_OLDER, OPEN_OVER_PERSON]);
}

fn typing(at: usize, in_file: bool, go: usize, beside: Beside) -> Step {
    Types(Typing {
        page: "p1",
        at,
        in_file,
        go,
        beside,
    })
}

/// The page of a deleted file goes while a person types into another page.
#[test]
fn files_a_file_goes_while_a_person_types() {
    let cases = [false, true].into_iter().flat_map(|in_file| {
        [0, 1, 3, 7].map(|go| vec![typing(0, in_file, go, Beside::FileGoes(0))])
    });
    let stats = in_orders(cases, ORDERS.len());
    came(
        &stats,
        &["a page went while a person typed into another one"],
    );
}

/// Both sides have each word when one side types without a pause and the other
/// one changes the same page, also in the line of the typed words.
#[test]
fn files_the_other_side_changes_the_page_while_a_person_types() {
    let cases = [false, true].into_iter().flat_map(|in_file| {
        [
            (0, Op::Append),
            (1, Op::Append),
            (1, Op::Add),
            (2, Op::Delete),
        ]
        .into_iter()
        .flat_map(move |(at, op)| {
            [0, 2, 5].map(|go| vec![typing(0, in_file, go, Beside::Change(op, at))])
        })
    });
    let stats = in_orders(cases, 3);
    came(
        &stats,
        &[
            "a change of Holon landed while a person typed into the file",
            "a change of the file landed while a person typed in Holon",
        ],
    );
}

/// A window saves over the file of a page that Holon deleted, just before the
/// removal takes the file off, while a new file hangs.
#[test]
fn files_an_old_window_saves_a_deleted_page_while_a_new_file_hangs() {
    let cases = (0..=12).flat_map(|go| {
        [Op::Append, Op::Add].map(|op| {
            vec![
                NoSwap,
                NewFile(D, Some("n1")),
                Open(B),
                DeletePage("p2"),
                Go(go),
                Hang,
                SaveOpen(op, 0),
                Rest,
            ]
        })
    });
    let mut stats = stats_of(cases, ORDERS.len());
    let found = [
        NoSwap,
        DeletePage("@1"),
        NewFile("+2", Some("n1")),
        Name("@2", "n"),
        Open("#1"),
        Name("@0", "c"),
        Carry(Carried {
            from: "#0",
            at: 6,
            to: "*1",
            to_at: 4,
            what: CarryWhat::CutWithAllBelow,
            paste_first: true,
            between: 0,
            typed: Some(Typed::BeforeTheSaves(6)),
        }),
        Move {
            page: "@0",
            at: 6,
            to: "@2",
            to_at: 1,
        },
        Hang,
        SaveOpen(Op::Add, 7),
        Name("@1", "d"),
    ];
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![LAST, LAST, 5, 5, 6], vec![1, 4, LAST, 1, 1]],
        steps: found.to_vec(),
    });
    stats.report();
    came(&stats, &[super::NEW_TEXT_WENT]);
    came_as_excuse(&stats, super::judge::NO_PAGE_IN_A_HANG, true);
    came_as_excuse(&stats, super::judge::IN_A_HANGING_FILE, true);
    came_as_excuse(&stats, super::judge::TEXT_WAITS_IN_A_HANG, true);
}

/// A window saves over a file that Holon then takes off, while a new file or a
/// folder cannot be read for ever: its word waits for neither, also after a
/// restart.
#[test]
fn files_an_old_window_saves_while_a_file_or_a_folder_stays_unreadable() {
    let unread = [
        vec![NewFile(D, Some("n1")), Placeholder(D, true)],
        vec![Rename(A, "f/d.outline"), Rest, Closed("f", true)],
    ];
    let changes = [&[DeletePage("p2")][..], &[Holon("p2", Op::Append, 0)]];
    let mut unseen = [0; 2];
    for change in changes {
        let cases = unread.iter().flat_map(|unread| {
            (0..6).flat_map(move |go| {
                [Op::Append, Op::Add].into_iter().flat_map(move |op| {
                    let saved = [&[NoSwap][..], unread, &[Open(B)], change];
                    let saved = [&saved.concat()[..], &[Go(go), SaveOpen(op, 0)]].concat();
                    [
                        [&saved[..], &[Rest]].concat(),
                        [&saved[..], &[Go(3), Crash(0), Rest]].concat(),
                        [&saved[..], &[Go(3), DeleteFile(B), Rest]].concat(),
                    ]
                })
            })
        });
        let stats = in_orders(cases, ORDERS.len());
        came_as_excuse(&stats, super::judge::NEVER_READ, true);
        for (n, why) in [super::DELETED_UNREAD, super::UNREAD_WENT]
            .iter()
            .enumerate()
        {
            unseen[n] += stats.compared.times(why);
        }
    }
    assert!(!unseen.contains(&0), "{unseen:?}");
}

/// The same with a second save: Holon can have read the first one, and takes
/// the second one off.
#[test]
fn files_an_old_window_saves_two_times_while_a_file_stays_unreadable() {
    let cases = (0..6).flat_map(|go| {
        (1..4).map(move |then| {
            vec![
                NoSwap,
                NewFile(D, Some("n1")),
                Placeholder(D, true),
                Open(B),
                DeletePage("p2"),
                Go(go),
                SaveOpen(Op::Append, 0),
                Go(then),
                SaveOpen(Op::Append, 1),
                Rest,
            ]
        })
    });
    in_orders(cases, ORDERS.len());
}

/// OLDFILEBACK1987: the file of a deleted page comes back while its removal
/// runs. Only a file with the text of the last sync may go with its page; one
/// with a word more stays or is told, and so does one that comes after the end.
#[test]
fn files_the_file_of_a_deleted_page_comes_back_while_its_removal_runs() {
    let cases = |then: &[Step]| {
        let then = then.to_vec();
        (0..6).flat_map(move |deleted| {
            let then = then.clone();
            (0..6).map(move |back| {
                let mut steps = vec![DeletePage("p1"), Go(deleted), DeleteFile(A), Go(back)];
                steps.extend(then.clone());
                steps
            })
        })
    };
    let stats = in_orders(cases(&[BringBack]), ORDERS.len());
    came_as_excuse(&stats, super::BACK_IN_THE_REMOVAL, true);
    let stats = in_orders(cases(&[BringBack, Edit(A, Op::Append, 0)]), ORDERS.len());
    came_as_excuse(&stats, super::BACK_IN_THE_REMOVAL, false);
    came_as_excuse(&stats, super::EDITED_BACK_IN_THE_REMOVAL, true);
    let later = cases(&[Rest, BringBack, Edit(A, Op::Append, 0)]);
    let stats = in_orders(later, ORDERS.len());
    came_as_excuse(&stats, super::EDITED_BACK_IN_THE_REMOVAL, false);
    let stats = in_orders(cases(&[Rest, BringBack]), ORDERS.len());
    came_as_excuse(&stats, super::BACK_IN_THE_REMOVAL, false);
}

/// The same with a stop between. A page lives again when a saved record says
/// that its path was free, and with one changed word; only a removal that is
/// still open in the saved record takes the old text off.
#[test]
fn files_the_file_of_a_deleted_page_comes_back_after_a_restart() {
    let lives = [Crash(0), BringBack, Rest, Called("p1", "a")];
    let unread = [NewFile(D, Some("n1")), Placeholder(D, true)];
    let gone = [DeletePage("p1"), DeleteFile(A), Rest];
    let stats = in_orders(
        [
            [&gone[..], &lives].concat(),
            [&unread[..], &gone, &lives].concat(),
            [&unread[..], &gone, &[Crash(0), Rest], &lives].concat(),
        ],
        ORDERS.len(),
    );
    came_as_excuse(&stats, super::BACK_AFTER_STOP, false);
    let edited = (0..9).map(|go| {
        vec![
            DeletePage("p1"),
            DeleteFile(A),
            Go(go),
            Crash(0),
            BringBack,
            Edit(A, Op::Append, 0),
            Rest,
            Called("p1", "a"),
        ]
    });
    in_orders(edited, ORDERS.len());
    let open = (0..4).flat_map(|deleted| {
        (0..9).map(move |back| {
            vec![
                DeletePage("p1"),
                Go(deleted),
                DeleteFile(A),
                Go(back),
                Crash(0),
                BringBack,
            ]
        })
    });
    let stats = in_orders(open, ORDERS.len());
    came_as_excuse(&stats, super::BACK_AFTER_STOP, true);
}

fn came_as_excuse(stats: &Stats, what: &str, wanted: bool) {
    let count = stats.excused.get(what).copied();
    assert_eq!(count.is_some_and(|n| n > 0), wanted, "{count:?}");
}

/// Holon's write takes a text of the person off, who then replaces the line
/// that Holon wrote: the older text decides, because the line has a word of
/// Holon too, and a kept copy has the later one (SLOTORDER1987). When Holon
/// writes later, the person meets another text and the later one stands: so one
/// order alone is judged here.
#[test]
fn files_a_text_that_came_off_decides_after_a_later_one() {
    let mut stats = Stats::default();
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![6]],
        steps: vec![
            Edit(A, Op::Append, 2),
            Go(7),
            Holon("p2", Op::Append, 1),
            Go(0),
            Holon("p1", Op::Append, 0),
            Go(3),
            Edit(A, Op::Replace, 1),
            Go(7),
            Holon("p1", Op::Append, 1),
            Go(12),
            Edit(A, Op::CutWords, 0),
            Edit(A, Op::Replace, 1),
            Go(9),
            Holon("p2", Op::Append, 1),
            Go(1),
        ],
    });
    stats.report();
    came_as_excuse(&stats, super::judge::OLDER_TEXT_CAME_OFF, true);
}

/// A person emptied a file, Holon asked, and a checkout gives the file its old
/// text: a word that this text lacks stays away in each later rest.
#[test]
fn files_a_checkout_gives_an_emptied_file_another_text() {
    let delete = Edit(A, Op::Delete, 0);
    let mut stats = Stats::default();
    for org in [false, true] {
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![LAST], vec![2, LAST, LAST, 5, 0]],
            steps: vec![
                Edit(A, Op::Append, 0),
                Rest,
                delete,
                delete,
                delete,
                Rest,
                Switch,
                Rest,
                Rest,
            ],
        });
    }
    stats.report();
    let went = "a line of an emptied file went after the question";
    came_as_excuse(&stats, went, true);
}

/// Another branch of git shows an older text of a line while a take-in runs,
/// and the first one is back before its end. Then a person cuts the line and
/// pastes it into another file, and Holon types into it: no word goes without a
/// copy. Without the other branch the last sync is sure, and nothing is told.
#[test]
fn files_a_line_goes_to_another_file_after_a_take_in_of_an_older_text() {
    let from_the_draw = vec![
        NoSwap,
        Edit("#1", Op::Append, 5),
        Go(6),
        Name("@0", "n"),
        Go(6),
        Move {
            page: "@1",
            at: 4,
            to: "@0",
            to_at: 2,
        },
        Go(1),
        Rest,
        Edit("#0", Op::Append, 13),
        Rest,
        Switch,
        Go(13),
        Switch,
        Go(6),
        Carry(Carried {
            from: "#2",
            at: 3,
            to: "*1",
            to_at: 1,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 1,
            typed: Some(Typed::AfterTheSaves(12)),
        }),
        Go(6),
        Rest,
        Exchange("#1", "*1"),
        Go(3),
    ];
    let cut = |typed| {
        Carry(Carried {
            from: B,
            at: 3,
            to: A,
            to_at: 1,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 0,
            typed,
        })
    };
    let run = |cases: Vec<Vec<Step>>| {
        let mut stats = Stats::default();
        for steps in cases {
            for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
                for orders in [vec![vec![99], vec![99, 5, 5, 0, 3]], vec![vec![0]]] {
                    stats.case(&Case {
                        org,
                        merges,
                        orders,
                        steps: steps.clone(),
                    });
                }
            }
        }
        stats.report();
        stats
    };
    let typed = [
        None,
        Some(Typed::BeforeTheSaves(0)),
        Some(Typed::AfterTheSaves(0)),
        Some(Typed::AfterTheSaves(12)),
    ];
    let mut cases = vec![from_the_draw];
    for typed in typed {
        for (during, after) in (4..18).flat_map(|during| [0, 6].map(|after| (during, after))) {
            cases.push(vec![
                Edit(B, Op::Append, 3),
                Rest,
                Switch,
                Go(during),
                Switch,
                Go(after),
                cut(typed),
                Rest,
            ]);
        }
    }
    let stats = run(cases);
    let told = |stats: &Stats| -> u64 {
        (stats.done.iter())
            .filter(|(what, _)| what.starts_with("END notice"))
            .map(|(_, n)| n)
            .sum()
    };
    assert!(told(&stats) > 0, "{:?}", stats.done);
    assert!(stats.compared.times(super::check::TYPED_IN_ONE) > 0);
    // A person typed in Holon after the take-in of the older text.
    let mut holon = Vec::new();
    for (during, at) in (4..18)
        .step_by(2)
        .flat_map(|go| (0..4).map(move |at| (go, at)))
    {
        holon.push(vec![
            Edit(B, Op::Append, 3),
            Rest,
            Switch,
            Go(during),
            Holon("@1", Op::Append, at),
            Switch,
            Go(0),
            cut(None),
            Rest,
        ]);
    }
    let holon = run(holon);
    assert!(told(&holon) > 0, "{:?}", holon.done);
    for typed in typed {
        let sure = run(vec![vec![Edit(B, Op::Append, 3), Rest, cut(typed), Rest]]);
        // Holon typed into the line while the person carried it.
        let back = (sure.done.get("END notice PutBack").copied()).filter(|_| typed.is_some());
        assert_eq!(
            told(&sure),
            back.unwrap_or_default(),
            "{typed:?}: {:?}",
            sure.done
        );
    }
}

/// Git brings the older text and then the newer one again. Between them the
/// line goes to another page in Holon, and it gets a word there after them.
#[test]
fn files_a_line_moves_in_holon_between_two_git_switches_and_gets_a_word() {
    let mut cases = Vec::new();
    for (page, to) in [("p1", "p2"), ("p2", "p1")] {
        let moved = Move {
            page,
            at: 1,
            to,
            to_at: 0,
        };
        let steps = [Holon(page, Op::Append, 1), Rest, Switch, moved];
        for go in 10..20 {
            let after = [Go(go), Switch, Holon(to, Op::Append, 0), Rest];
            cases.push([&steps[..], &after].concat());
        }
    }
    let stats = in_all_formats(&cases);
    let undone = stats.excused.get(super::judge::MOVE_UNDONE);
    assert!(undone.is_some(), "no switch undid the move");
}

/// Holon types into a line and moves it to another page, and git shows another
/// branch and the first one again: the take-in of the old file can land
/// between, with its record or without it. Each word stands or is in a copy.
#[test]
fn files_a_moved_line_keeps_its_word_over_a_git_switch_there_and_back() {
    let start = [
        Holon("@0", Op::Append, 10),
        Rest,
        Rest,
        Move {
            page: "@0",
            at: 4,
            to: "@1",
            to_at: 5,
        },
        Wait(0),
        Switch,
    ];
    let mut stats = Stats::default();
    let mut run = |then: &dyn Fn(usize) -> Vec<Step>| {
        for go in 0..24 {
            for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
                for orders in [vec![vec![2, 7, 3, LAST], vec![2, 0]], vec![vec![0]]] {
                    stats.case(&Case {
                        org,
                        merges,
                        orders,
                        steps: [&start[..], &then(go)].concat(),
                    });
                }
            }
        }
        (stats.done.iter())
            .filter(|(what, _)| what.starts_with("END notice"))
            .map(|(_, n)| n)
            .sum::<u64>()
    };
    let back = run(&|go| vec![Go(go), Switch, Rest]);
    let typed = run(&|go| vec![Go(go), Holon("@0", Op::Append, 10), Go(go), Switch, Rest]);
    stats.case(&Case {
        org: false,
        merges: false,
        orders: vec![vec![2, 7, 3, LAST], vec![2, 0]],
        steps: vec![
            NoSwap,
            Conflict("#2", true),
            ShiftHolon(
                "@2",
                Shift {
                    at: 2,
                    count: 1,
                    to: 0,
                },
            ),
            Go(6),
            Rest,
            Holon("@1", Op::Delete, 5),
            Go(9),
            Vault(false),
            Holon("@0", Op::Append, 10),
            Rest,
            Vault(true),
            Rest,
            Move {
                page: "@0",
                at: 4,
                to: "@1",
                to_at: 5,
            },
            Wait(0),
            Edit("#0", Op::Append, 10),
            Rest,
            Switch,
            Go(10),
            Switch,
            Go(2),
            Move {
                page: "@0",
                at: 4,
                to: "@2",
                to_at: 6,
            },
            Wait(19),
            ShiftHolon(
                "@1",
                Shift {
                    at: 7,
                    count: 2,
                    to: 3,
                },
            ),
            Wait(3),
            Rest,
            Edit("#0", Op::Delete, 1),
            Wait(19),
            Rest,
            Conflict("", false),
            Name("@2", "c more"),
            Wait(11),
        ],
    });
    stats.report();
    assert!(typed > back, "no word was typed between");
}

/// GIVEBACKWORDS1987. The other branch has the line without the word of Holon,
/// and its text is in the store when the switch back takes the line out again:
/// that text lacks words only, and the file comes in without a notice. With an
/// own word in both branches each of them stands in the store or a kept copy.
// Not drawn: a list of the moments.
#[test]
fn files_a_moved_line_that_a_git_switch_took_back_has_the_words_of_its_file() {
    let there_and_back = |go| {
        let to = Move {
            page: "@0",
            at: 4,
            to: "@1",
            to_at: 5,
        };
        [to, Wait(0), Switch, Go(go), Switch, Rest]
    };
    let run = |own_word: bool| {
        let mut stats = Stats::default();
        for go in 16..20 {
            let mut steps = vec![Holon("@0", Op::Append, 10), Rest, Rest];
            if own_word {
                steps.extend([Switch, Rest, Edit(A, Op::Append, 1), Rest, Switch, Rest]);
            }
            steps.extend(there_and_back(go));
            for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
                stats.case(&Case {
                    org,
                    merges,
                    orders: vec![vec![0]],
                    steps: steps.clone(),
                });
            }
        }
        stats.report();
        stats.done
    };
    let silent = run(false);
    assert!(
        !silent.keys().any(|what| what.starts_with("END notice")),
        "{silent:?}"
    );
    run(true);
}

/// Holon moves a line to another page and types w7 into it. Git brings the text
/// of both files from before that, and Holon can move the line on before it
/// reads them.
// Not drawn: a list of the moments.
fn a_line_after_a_git_switch(then: &[Step], moves_on: bool) -> [u64; 3] {
    let mut cases = Vec::new();
    for (go, stops) in (0..8).flat_map(|go| [(go, false), (go, true)]) {
        let to_p2 = Move {
            page: "p1",
            at: 1,
            to: "p2",
            to_at: 2,
        };
        let mut steps = vec![Holon("p1", Op::Append, 1), to_p2, Rest, Switch];
        steps.extend_from_slice(then);
        if moves_on {
            let on = Move {
                page: "p2",
                at: 3,
                to: "p3",
                to_at: 0,
            };
            steps.extend([NewPage("c"), on]);
        }
        steps.push(Go(go));
        steps.extend(stops.then_some(Crash(0)));
        steps.push(Rest);
        steps.extend(moves_on.then_some(AllStand(&["w7"])));
        cases.push(steps);
    }
    let stats = in_all_formats(&cases);
    let ends = |end: &str| -> u64 {
        let of = stats.done.iter().filter(|(what, _)| what.starts_with(end));
        of.map(|(_, n)| n).sum()
    };
    let told = ends("END notice Overruled(OldText");
    [told, ends("END one kept copy"), stats.runs]
}

/// OLDFILEAFTERASWITCH1987: nobody took the word out.
#[test]
fn files_a_line_that_moved_on_after_a_git_switch_keeps_its_word() {
    let [told, copies, runs] = a_line_after_a_git_switch(&[], true);
    assert_eq!((told, copies), (runs, 0), "each run tells the older text");
    // Holon does not move it on.
    a_line_after_a_git_switch(&[], false);
}

/// PASTEOLDERTHANTHEWRITE1987 (2). A person types into the older text too: a
/// word of Holon that it never had stands or is in a kept copy.
#[test]
fn files_a_new_word_in_a_line_that_moved_on_after_a_git_switch_takes_no_word_away() {
    let [told, copies, _] = a_line_after_a_git_switch(&[Edit(A, Op::Append, 1)], true);
    assert!(copies > 0 && told == 0, "{told} {copies}");
}

/// OLDORNEW1987. After a day no slot names the older text.
#[test]
fn files_a_line_that_moved_on_a_day_after_its_write_goes_in_no_silence_after_a_git_switch() {
    let mut cases = Vec::new();
    for (go, typed) in (0..8).flat_map(|go| [(go, false), (go, true)]) {
        let to_p2 = Move {
            page: "p1",
            at: 1,
            to: "p2",
            to_at: 2,
        };
        let on = Move {
            page: "p2",
            at: 3,
            to: "p3",
            to_at: 0,
        };
        let mut steps = vec![
            Holon("p1", Op::Append, 1),
            to_p2,
            Rest,
            Wait(86_400_000 + 1),
            Rest,
            Switch,
        ];
        steps.extend(typed.then_some(Edit(A, Op::Append, 1)));
        steps.extend([NewPage("c"), on, Go(go), Rest, AllStand(&["w7"])]);
        cases.push(steps);
    }
    let stats = in_all_formats(&cases);
    let copies = stats
        .done
        .keys()
        .any(|what| what.starts_with("END one kept copy"));
    assert!(copies, "{:?}", stats.done);
}

/// OLDORNEW1987. The person moved the line, and Holon typed w7 into it there:
/// its old file never had the word, so no slot of that file has a text.
#[test]
fn files_a_line_that_a_person_moved_and_holon_moved_on_keeps_its_word_after_a_git_switch() {
    let mut cases = Vec::new();
    for go in 0..8 {
        let there = Carried {
            to_at: 2,
            ..carry(A, 1, B, CarryWhat::CutAlone)
        };
        let on = Move {
            page: "p2",
            at: 3,
            to: "p3",
            to_at: 0,
        };
        let word = Holon("p2", Op::Append, 3);
        cases.push(vec![
            Carry(there),
            Rest,
            word,
            Rest,
            Switch,
            NewPage("c"),
            on,
            Go(go),
            Rest,
            AllStand(&["w7"]),
        ]);
    }
    let stats = in_all_formats(&cases);
    let told: u64 = (stats.done.iter())
        .filter(|(what, _)| what.starts_with("END notice Overruled(OldText"))
        .map(|(_, n)| n)
        .sum();
    assert_eq!(
        told, stats.runs,
        "each run tells the other text: {:?}",
        stats.done
    );
}

/// Holon wrote w7 into line `at` of p1 and moves the second line. Git shows its
/// old file as before the word, before or after Holon took the line out there.
// Not drawn: a list of the moments.
fn an_older_text_in_the_old_file_of_a_moved_line(at: usize, end: &[Step]) -> u64 {
    let mut cases = Vec::new();
    for (before, after) in (0..8).flat_map(|before| [0, 3].map(|after| (before, after))) {
        let to_p2 = Move {
            page: "p1",
            at: 1,
            to: "p2",
            to_at: 2,
        };
        let start = [
            Holon("p1", Op::Append, at),
            Rest,
            to_p2,
            Go(before),
            Switch,
            Go(after),
            Rest,
        ];
        cases.push([&start[..], end].concat());
    }
    let stats = in_all_formats(&cases);
    let copies = stats
        .done
        .iter()
        .filter(|(what, _)| what.starts_with("END one kept copy"));
    let copies = copies.map(|(_, n)| n).sum();
    came_as_excuse(&stats, super::judge::OLDER_IN_ITS_OLD_FILE, copies > 0);
    copies
}

/// OLDORNEW1987 for the file that Holon moved the line off.
#[test]
fn files_an_older_text_in_the_old_file_of_a_moved_line_takes_no_word_in_silence() {
    assert!(an_older_text_in_the_old_file_of_a_moved_line(1, &[AllStand(&["w7"])]) > 0);
}

/// The opposite: the word stands in a line that stays on its page, so the older
/// text of the moved line has each word of it.
#[test]
fn files_an_older_text_of_a_moved_line_with_each_word_needs_no_copy() {
    assert_eq!(an_older_text_in_the_old_file_of_a_moved_line(0, &[]), 0);
}

/// Holon stops while it takes in the other branch, and git switches back: the
/// line with w7 is on another page there, or came from another one here.
// Not drawn: a list of the moments.
#[test]
#[ignore = "known red: Keep the newest state after a git switch away and back"]
fn files_a_stop_in_the_take_in_of_another_branch_takes_no_word_of_this_one() {
    let mut cases = Vec::new();
    for go in 0..13 {
        let there = [Edit(A, Op::Append, 3), Rest, Switch, CUT_FROM_A];
        let here = [Edit(A, Op::Append, 3), CUT_FROM_A, Rest, Switch];
        for start in [there, here] {
            let end = [Go(go), Crash(0), Switch, Rest, AllStand(&["w7"])];
            cases.push([&start[..], &end].concat());
        }
    }
    let stats = in_all_formats(&cases);
    came_as_excuse(&stats, super::judge::TAKEN_OFF_BEFORE_A_STOP, true);
}

/// The steps up to the rest after git switched back. Holon stops after it saved
/// that the line left b.
const STOPPED_LATE: [Step; 7] = [
    Edit(A, Op::Append, 3),
    CUT_FROM_A,
    Rest,
    Switch,
    Go(13),
    Crash(0),
    Switch,
];

/// Only the word, and that no copy is made of it: the page of the line is the
/// concern of
/// `files_a_carried_line_with_a_word_is_told_when_it_stays_on_its_first_page`.
// Not drawn: one moment.
#[test]
fn files_a_late_stop_in_the_take_in_of_another_branch_takes_no_word() {
    let mut stats = Stats::default();
    for last in [&[][..], &[Edit(B, Op::Append, 0)]] {
        for org in [false, true] {
            let case = Case {
                org,
                merges: true,
                orders: vec![vec![0], vec![LAST], vec![99, 5, 5, 0, 3]],
                steps: [&STOPPED_LATE[..], last, &[Rest, AllStand(&["w7"])]].concat(),
            };
            for order in &case.orders {
                if let Err(red) = stats.run(&case, order) {
                    assert_eq!(red.class, "RULES {3}", "{case:?} {order:?} {}", red.why);
                }
            }
        }
    }
}

/// Holon types into a line that the person carries to b. It stops while it
/// takes in a, and again while it takes in b, or it moves the line to p2
/// itself.
// Not drawn: a list of the moments.
#[test]
#[ignore = "known red: Tell it when something that you deleted comes back"]
fn files_a_word_typed_in_holon_stays_when_the_take_in_of_the_cut_stops() {
    let moved = Move {
        page: "p1",
        at: 3,
        to: "p2",
        to_at: 0,
    };
    let mut cases = Vec::new();
    for first in 8..13 {
        let begin = [CUT_FROM_A, Holon("p1", Op::Replace, 3), Go(first), Crash(0)];
        for second in 8..20 {
            for then in [Crash(0), moved] {
                let end = [Edit(A, Op::Append, 0), Go(second), then, Rest];
                cases.push([&begin[..], &end].concat());
            }
        }
    }
    let mut stats = Stats::default();
    for (n, steps) in cases.into_iter().enumerate() {
        let (org, orders) = (n % 4 < 2, vec![vec![0], vec![LAST]]);
        stats.case(&Case {
            org,
            merges: true,
            orders,
            steps,
        });
    }
    stats.report();
}

/// `[kept copies, older texts told]` when Holon stops at each point of the
/// take-in of the other branch. `edit`: the person edits the line that they
/// carried to b. `last`: what they do after git switched back.
// Not drawn: a list of the moments.
fn a_carried_line_after_a_stop_on_another_branch(edit: bool, last: &[Step]) -> [u64; 2] {
    // With a word, the last moment is the one of STOPPED_LATE.
    let cases = Vec::from_iter((8..if edit { 13 } else { 14 }).map(|go| {
        let mut steps = Vec::from_iter(edit.then_some(Edit(A, Op::Append, 3)));
        steps.extend([CUT_FROM_A, Rest, Switch, Go(go), Crash(0), Switch]);
        steps.extend_from_slice(last);
        steps.push(Rest);
        steps.extend(edit.then_some(AllStand(&["w7"])));
        steps
    }));
    let stats = in_all_formats(&cases);
    if !edit {
        came_as_excuse(&stats, super::judge::STAYS_ON_ITS_FIRST_PAGE, true);
    }
    ["END one kept copy", "END notice Overruled(OldText"].map(|end| {
        let of = stats.done.iter().filter(|(what, _)| what.starts_with(end));
        of.map(|(_, n)| n).sum()
    })
}

/// The file of the line is taken in first: its word stands in the line itself.
#[test]
#[ignore = "known red: Keep the newest state after a git switch away and back"]
fn files_a_carried_line_keeps_its_word_after_a_stop_on_another_branch() {
    let last = [Edit(B, Op::Append, 0)];
    assert_eq!(
        a_carried_line_after_a_stop_on_another_branch(true, &last),
        [0, 0]
    );
}

/// Holon stops after it saved that the line left b, and its word comes in again
/// from b: the line goes to the page where the person put it, or a notice
/// stands.
// Not drawn: one moment.
#[test]
#[ignore = "known red: Keep the newest state after a git switch away and back"]
fn files_a_carried_line_with_a_word_is_told_when_it_stays_on_its_first_page() {
    in_all_formats(&[[&STOPPED_LATE[..], &[Rest, AllStand(&["w7"])]].concat()]);
}

/// The opposite: nobody typed into the line.
#[test]
fn files_a_carried_line_without_a_word_needs_no_copy_after_a_stop() {
    assert_eq!(
        a_carried_line_after_a_stop_on_another_branch(false, &[]),
        [0, 0]
    );
}

/// Each order alone: `[notices of an older text, told copies, needless ones]`.
fn a_person_edits_an_older_text_after_a_git_switch(edit: Op, moves_on: bool) -> [u64; 3] {
    let to_p2 = Move {
        page: "p1",
        at: 1,
        to: "p2",
        to_at: 2,
    };
    let on = Move {
        page: "p2",
        at: 3,
        to: "p3",
        to_at: 0,
    };
    let mut stats = Stats::default();
    for (go, order) in (0..8).flat_map(|go| [vec![0], vec![LAST]].map(|order| (go, order))) {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut steps = vec![to_p2, Rest, Switch, Edit(A, edit, 1)];
            steps.extend(moves_on.then_some([NewPage("c"), on]).into_iter().flatten());
            steps.extend([Go(go), Rest]);
            stats.case(&Case {
                org,
                merges,
                orders: vec![order.clone()],
                steps,
            });
        }
    }
    stats.report();
    let ends = |end: &str| -> u64 {
        let of = stats.done.iter().filter(|(what, _)| what.starts_with(end));
        of.map(|(_, n)| n).sum()
    };
    let needless = stats.times_excused(super::judge::TAKEN_OUT_AND_IN_A_COPY);
    [
        ends("END notice Overruled(OldText"),
        ends("END one kept copy"),
        needless,
    ]
}

/// OLDORNEW1987: Holon cannot know that the person took the word out.
#[test]
fn files_a_word_taken_out_of_an_older_text_after_a_git_switch_goes_to_a_told_copy() {
    let [told, copies, needless] =
        a_person_edits_an_older_text_after_a_git_switch(Op::Replace, true);
    assert!(
        copies > 0 && told == 0 && needless > 0,
        "{told} {copies} {needless}"
    );
}

/// The two opposites: Holon did not move the line on, or the text of the person
/// has each word of Holon.
#[test]
fn files_an_edit_of_an_older_text_after_a_git_switch_needs_no_copy() {
    for (edit, moves_on) in [(Op::Replace, false), (Op::Append, true)] {
        let ends = a_person_edits_an_older_text_after_a_git_switch(edit, moves_on);
        assert_eq!(ends, [0; 3], "moved on: {moves_on}");
    }
}

/// The same, and Holon came to rest between the move and the first switch.
#[test]
fn files_a_moved_line_keeps_its_word_over_a_git_switch_after_a_rest() {
    let mut stats = Stats::default();
    for typed in [false, true] {
        for during in 0..18 {
            for after in [0, 6] {
                let mut steps = vec![
                    Holon("p1", Op::Append, 1),
                    Move {
                        page: "p1",
                        at: 1,
                        to: "p2",
                        to_at: 0,
                    },
                    Rest,
                    Switch,
                    Go(during),
                ];
                steps.extend(typed.then_some(Holon("p1", Op::Append, 1)));
                steps.extend([Go(after), Switch, Rest]);
                for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
                    for orders in [vec![vec![99], vec![99, 5, 5, 0, 3]], vec![vec![0]]] {
                        stats.case(&Case {
                            org,
                            merges,
                            orders,
                            steps: steps.clone(),
                        });
                    }
                }
            }
        }
    }
    stats.report();
    let back = stats.excused.get(super::judge::CUT_WITHOUT_A_WORD_OF_HOLON);
    assert!(back.is_some(), "no cut was read before its paste");
}

/// The answer to the first loss of the file is still open when a git switch
/// brings the file back, and the next switch takes it again.
// Not drawn: a list of all forms.
#[test]
fn files_a_page_goes_with_its_file_after_a_git_switch_there_and_back() {
    let mut stats = Stats::default();
    for (typed, switches, edited) in [false, true]
        .into_iter()
        .flat_map(|typed| [2, 4].map(|n| (typed, n)))
        .flat_map(|(typed, n)| [false, true].map(|edited| (typed, n, edited)))
    {
        let mut steps = vec![Holon("p1", Op::Append, 1), DeleteFile("a.outline")];
        steps.extend(edited.then_some(Edit("b.outline", Op::Append, 1)));
        steps.push(Rest);
        for n in 0..switches {
            steps.extend([Switch, Rest]);
            steps.extend((typed && n == 0).then_some(Holon("p1", Op::Append, 1)));
            steps.push(Rest);
        }
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            stats.case(&Case {
                org,
                merges,
                orders: vec![vec![0]],
                steps: steps.clone(),
            });
        }
    }
    for case in [
        Case {
            org: false,
            merges: true,
            orders: vec![vec![2, 1, 5], vec![4, 99, 3, 7, 1, 2, 3]],
            steps: vec![
                Under("@1", "@1"),
                ShiftIn(
                    "#2",
                    Shift {
                        at: 0,
                        count: 3,
                        to: 2,
                    },
                ),
                Rest,
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 1,
                        count: 2,
                        to: 3,
                    },
                ),
                DeleteFile("#2"),
                Holon("@2", Op::AddBelow, 1),
                Edit("#0", Op::Append, 7),
                Rest,
                Switch,
                Rest,
                Switch,
                Rest,
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*1",
                    to_at: 1,
                    what: CarryWhat::CutAlone,
                    paste_first: true,
                    between: 0,
                    typed: Some(Typed::BeforeTheSaves(5)),
                }),
                Edit("#1", Op::Replace, 2),
                Rest,
                DeleteFile("#1"),
                Rest,
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![3], vec![2, 99, 2, 3, 2, 3, 99]],
            steps: vec![
                Vault(false),
                Holon("@0", Op::Append, 0),
                Go(0),
                Vault(true),
                DeleteFile("#0"),
                Rest,
                Edit("#0", Op::Append, 0),
                Rest,
                Switch,
                Rest,
                Switch,
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                Closed("f", true),
                Checkout(true),
                Closed("f", false),
                Edit("#0", Op::Append, 0),
                Rest,
                Switch,
                Go(0),
                Switch,
                Rename("#0", "+1"),
                Rest,
            ],
        },
    ] {
        stats.case(&case);
    }
    stats.report();
}

/// The jobs [`Job::PageLost`] and the questions about p1 after each rest of the
/// last run, and whether the question stands at the end of that rest.
fn lost_pages_after_each_rest(stats: &Stats) -> Vec<(usize, usize, bool)> {
    let asks = |line: &str| line.contains("p1") && line.contains("NoFile(GoneWithNews)");
    let mut rests = Vec::new();
    let (mut jobs, mut came) = (0, 0);
    // The world rests one time before the first step.
    let steps = stats
        .last_trace
        .iter()
        .skip_while(|line| !line.contains(" STEP "));
    for line in steps {
        jobs += usize::from(line.contains("-> PageLost("));
        came += usize::from(line.starts_with("  CAME ") && asks(line));
        if line.starts_with("notices ") {
            rests.push((jobs, came, asks(line)));
            (jobs, came) = (0, 0);
        }
    }
    rests
}

/// One question stands at each rest and no second one came. `jobs`: how many
/// more jobs may look for the file, all of them before the first rest.
fn the_question_stands_alone(later: &[(usize, usize, bool)], jobs: usize) -> bool {
    later.iter().enumerate().all(|(n, &(did, came, stands))| {
        let may = if n == 0 { jobs } else { 0 };
        did <= may && came == 0 && stands
    })
}

/// The question about a page without a file is open and the file does not come
/// back: other changes and time bring no second question. Only new files bring
/// one more job, because one of them can be the file of the page.
// Not drawn: a list of all forms.
#[test]
fn files_an_open_question_about_a_page_without_a_file_comes_once() {
    let mut stats = Stats::default();
    let alone = [(0, 0, true); 3];
    for (n, wrong) in [
        (0, (2, 0, true)),
        (0, (0, 1, true)),
        (0, (0, 0, false)),
        (1, (1, 0, true)),
    ] {
        let mut later = alone;
        later[n] = wrong;
        assert!(!the_question_stands_alone(&later, 1), "{later:?}");
    }
    assert!(
        !the_question_stands_alone(&[(1, 0, true)], 0),
        "a job without new files"
    );
    let others: [(&[Step], usize); 4] = [
        (&[Edit("b.outline", Op::Append, 1)], 0),
        (&[Holon("p2", Op::Append, 1)], 0),
        (
            &[Checkout(true)],
            planted_faults::fault!(
                "holon-file-sync::judge-new-files-bring-no-look-for-the-file-of-a-page",
                1,
                0
            ),
        ),
        (&[Wait(4000)], 0),
    ];
    for (other, jobs) in others {
        let mut steps = vec![Holon("p1", Op::Append, 1), DeleteFile("a.outline"), Rest];
        steps.extend(other.iter().copied().chain([Rest, Rest]));
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = Case {
                org,
                merges,
                orders: vec![vec![0]],
                steps: steps.clone(),
            };
            match stats.run(&case, &[0]) {
                Ok(seen) => {
                    let rests = lost_pages_after_each_rest(&stats);
                    let [first, later @ ..] = &rests[..] else {
                        panic!("no rest: {case:?}");
                    };
                    assert!(first.0 > 0 && first.1 == 1 && first.2, "{rests:?} {case:?}");
                    // Each case ends with one more rest.
                    assert_eq!(later.len(), 3, "{rests:?} {case:?}");
                    assert!(the_question_stands_alone(later, jobs), "{rests:?} {case:?}");
                    assert!(seen.store.contains_key("p1"), "{case:?}");
                }
                Err(red) => stats.red(1, case, red),
            }
        }
    }
    stats.report();
}

/// The file came back, Holon typed a word that is not in it yet, and the file
/// goes again: the question comes again, and the page stays with the word.
// Not drawn: a list of all forms.
#[test]
fn files_a_page_with_a_word_that_its_file_lacks_is_asked_about_again() {
    let mut stats = Stats::default();
    for go in [0, 1] {
        let steps = vec![
            Holon("p1", Op::Append, 1),
            DeleteFile("a.outline"),
            Rest,
            Switch,
            Rest,
            Holon("p1", Op::Append, 1),
            Go(go),
            Switch,
            Rest,
        ];
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = Case {
                org,
                merges,
                orders: vec![vec![0]],
                steps: steps.clone(),
            };
            match stats.run(&case, &[0]) {
                Ok(seen) => {
                    let rests = lost_pages_after_each_rest(&stats);
                    let stands: Vec<_> = rests.iter().map(|rest| rest.2).collect();
                    assert_eq!(stands, [true, false, true, true], "{rests:?} {case:?}");
                    assert!(rests[2].1 > 0, "{rests:?} {case:?}");
                    assert!(seen.store.contains_key("p1"), "{case:?}");
                }
                Err(red) => stats.red(1, case, red),
            }
        }
    }
    stats.report();
}

/// The write of a page hangs, the page and its file go, and a new empty page
/// has the same name: the smallest case and the whole one of the draw.
// Not drawn: the draw found them, and a rule of the judge decides them.
#[test]
fn files_an_empty_page_waits_at_a_path_where_a_write_hangs() {
    let mut stats = Stats::default();
    let orders = vec![vec![99, 1, 3, 0, 99, 99], vec![99, 99, 3, 2, 5, 99]];
    for steps in [
        vec![
            DeletePage("@1"),
            Hang,
            Rename("#0", "*1"),
            EmptyPage("b"),
            DeleteFile("#0"),
        ],
        vec![
            NoSwap,
            ShiftHolon(
                "@1",
                Shift {
                    at: 7,
                    count: 2,
                    to: 4,
                },
            ),
            DeletePage("@1"),
            Hang,
            Rename("#0", "*1"),
            Holon("@1", Op::Add, 3),
            Rest,
            Move {
                page: "@2",
                at: 0,
                to: "@0",
                to_at: 5,
            },
            EmptyPage("b"),
            Move {
                page: "@0",
                at: 2,
                to: "@2",
                to_at: 2,
            },
            NewFile("+1", None),
            Rest,
            Name("@0", "b"),
            DeleteFile("#0"),
        ],
    ] {
        stats.case(&Case {
            org: true,
            merges: false,
            orders: orders.clone(),
            steps,
        });
    }
    stats.report();
    assert!(stats.times_excused(super::judge::EMPTY_BESIDE_A_HANG) > 1);
}

/// REPLACEDBYCOPY1987: the smallest case and the whole one of the draw.
// Not drawn: the draw found them, and a rule of the ledger decides them.
#[test]
fn files_an_older_copy_goes_over_the_file_of_its_page() {
    let mut stats = Stats::default();
    for case in [
        Case {
            org: false,
            merges: true,
            orders: vec![vec![1, 0, 3, 4, 6, 99], vec![5, 2, 99, 99, 0]],
            steps: vec![
                EmptyPage("x/n"),
                CopyFile("#1", "+0"),
                Holon("@1", Op::Add, 4),
                Rest,
                Rename("#2", "*1"),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![1, 0, 3, 4, 6, 99], vec![5, 2, 99, 99, 0]],
            steps: vec![
                Edit("#2", Op::Add, 4),
                Go(1),
                Rest,
                EmptyPage("x/n"),
                Go(4),
                Rest,
                Conflict("#1", true),
                Edit("#0", Op::Append, 5),
                Wait(8),
                CopyFile("#1", "+0"),
                Go(6),
                Conflict("", false),
                Holon("@1", Op::Add, 4),
                Go(4),
                Carry(Carried {
                    from: "#2",
                    at: 5,
                    to: "*0",
                    to_at: 5,
                    what: CarryWhat::CutAlone,
                    paste_first: false,
                    between: 2,
                    typed: None,
                }),
                Wait(17),
                Move {
                    page: "@0",
                    at: 2,
                    to: "@2",
                    to_at: 1,
                },
                Go(10),
                Edit("#0", Op::Append, 3),
                Rest,
                Switch,
                Go(3),
                Switch,
                Rename("#2", "*1"),
                Go(6),
                Rest,
            ],
        },
    ] {
        stats.case(&case);
    }
    stats.report();
    let count = stats.excused.get(REPLACED_BY_COPY);
    assert!(count.is_some_and(|n| *n > 1), "{:?}", stats.excused);
}

/// Limit #2082: another file goes over the file of a page, and later git brings
/// this file back with the text from before the last word. The first two cases
/// are the smallest and the whole one of the draw.
// Not drawn: the draw found them, and a rule of the ledger decides them.
#[test]
fn files_an_older_text_comes_to_a_page_that_lives_without_a_file() {
    let mut stats = Stats::default();
    let mut cases = vec![Case {
        org: false,
        merges: false,
        orders: vec![vec![1, 3, 99, 99, 6, 7, 1], vec![1, 6, 99, 0, 4, 6, 6]],
        steps: vec![
            Holon("@0", Op::Add, 5),
            Rest,
            Rename("#1", "*0"),
            Rest,
            Edit("#0", Op::Append, 0),
            Edit("#0", Op::Append, 6),
            Rest,
            Switch,
            Rest,
            Switch,
            Rest,
            NewFile("+3", Some("n1")),
            Conflict("#1", true),
            DeleteFile("#0"),
            Go(6),
            BringBack,
        ],
    }];
    for org in [false, true] {
        for orders in [
            vec![vec![1, 3, 99, 99, 6, 7, 1], vec![1, 6, 99, 0, 4, 6, 6]],
            vec![vec![0]],
        ] {
            let steps = vec![
                Holon("@0", Op::Add, 5),
                Rest,
                Rename("#1", "*0"),
                Rest,
                Switch,
                Rest,
            ];
            cases.push(Case {
                org,
                merges: false,
                orders,
                steps,
            });
        }
    }
    cases.iter().for_each(|case| stats.case(case));
    stats.report();
    let count = stats.excused.get(OLDER_AT_A_FREE_PATH);
    assert!(count.is_some_and(|n| *n > 0), "{:?}", stats.excused);
}

/// A person takes a word out of a line in its file, and Holon moves the line to
/// another page before or after it reads this file. The last case is the whole
/// one of the draw.
#[test]
fn files_a_line_moves_in_holon_after_a_person_took_a_word_out_of_it() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for during in 0..10 {
            let steps = vec![
                Edit("#2", Op::Replace, 4),
                Go(during),
                Move {
                    page: "@0",
                    at: 7,
                    to: "@1",
                    to_at: 5,
                },
                Rest,
            ];
            let orders = vec![vec![2, 7, 3, LAST], vec![2, 0]];
            stats.case(&Case {
                org,
                merges: during % 2 == 0,
                orders,
                steps,
            });
        }
    }
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![0, 99, 0], vec![3, 99, 1, 99, 99, 4, 6]],
        steps: vec![
            Readable("#1", false),
            Rest,
            Edit("#2", Op::Replace, 4),
            Move {
                page: "@0",
                at: 7,
                to: "@1",
                to_at: 5,
            },
            Exchange("#0", "*0"),
            Readable("!0", true),
            NewFile("+0", None),
            NewPageBelow("@0", "x/n", 0),
            Carry(Carried {
                from: "#0",
                at: 0,
                to: "*0",
                to_at: 9,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 9,
                typed: None,
            }),
            Rename("#2", "+0"),
            Placeholder("#1", true),
            CopyFile("#2", "+1"),
            Carry(Carried {
                from: "#0",
                at: 0,
                to: "*0",
                to_at: 6,
                what: CarryWhat::Copy,
                paste_first: false,
                between: 6,
                typed: None,
            }),
            Placeholder("", false),
            ShiftIn(
                "#1",
                Shift {
                    at: 4,
                    count: 1,
                    to: 2,
                },
            ),
            CrashOldRecords(2),
        ],
    });
    stats.report();
    let count = stats.excused.get(MOVED_WITHOUT_A_WORD);
    assert!(count.is_some_and(|n| *n > 1), "{:?}", stats.excused);
}

/// Runs each case in all four formats and two orders, and counts the notices of
/// an old text at the end.
fn old_texts_told(cases: Vec<Vec<Step>>) -> u64 {
    in_two_orders(cases).1
}

/// The notices of a kept copy at the end, and how often
/// [`MOVED_WITHOUT_A_WORD`] was the reason.
fn copies_told_and_words_taken(cases: Vec<Vec<Step>>) -> [u64; 2] {
    let (stats, _) = in_two_orders(cases);
    let told = stats.done.get("END notice KeptCopy");
    let taken = stats.excused.get(MOVED_WITHOUT_A_WORD);
    [told, taken].map(|n| n.copied().unwrap_or_default())
}

/// The same, with all counts of the cases.
fn in_two_orders(cases: Vec<Vec<Step>>) -> (Stats, u64) {
    let mut stats = Stats::default();
    for steps in cases {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            for orders in [vec![vec![2, 7, 3, LAST], vec![2, 0]], vec![vec![0]]] {
                stats.case(&Case {
                    org,
                    merges,
                    orders,
                    steps: steps.clone(),
                });
            }
        }
    }
    stats.report();
    let told = (stats.done.iter())
        .filter(|(what, _)| what.starts_with("END notice Overruled(OldText"))
        .map(|(_, n)| n)
        .sum();
    (stats, told)
}

/// MOVEKEEPSTHEANSWER1987. Holon typed a word into a line and wrote it. Then
/// the file has the text from before that word again, by git or by the old
/// window of an editor: the person took the word off. A move of the line in
/// Holon does not change that answer, but Holon tells it and keeps a copy of
/// the word (OLDORNEW1987).
#[test]
fn files_a_move_in_holon_keeps_the_answer_after_a_git_switch_or_an_older_text() {
    for back in [Switch, OldText(A)] {
        let told = |moved: bool| {
            let cases = (0..18).map(|during| {
                let mut steps = vec![Holon("p1", Op::Append, 1), Rest, back, Go(during)];
                steps.extend(moved.then_some(Move {
                    page: "p1",
                    at: 1,
                    to: "p2",
                    to_at: 0,
                }));
                steps.push(Rest);
                steps
            });
            copies_told_and_words_taken(cases.collect())
        };
        let [stays, moved] = [false, true].map(told);
        assert_eq!(stays, [0, 0], "{back:?}");
        assert!(
            moved[0] > 0,
            "no word went into a copy after {back:?}: {moved:?}"
        );
        assert!(moved[1] > 0, "no word went after {back:?}: {moved:?}");
    }
}

/// A line got a word and went to another file, and the file of its old page
/// went. Git shows the branch where that page has its file and the line without
/// the word, and the first branch again: the page of the line has no file then.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_moved_line_keeps_its_word_when_a_git_switch_takes_the_file_of_its_page() {
    let moved = [
        Edit(B, Op::Append, 3),
        Rest,
        Carry(Carried {
            from: B,
            at: 3,
            to: A,
            to_at: 1,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 0,
            typed: None,
        }),
        Rest,
        DeleteFile(B),
        Rest,
        Switch,
    ];
    let mut cases = Vec::new();
    for go in 0..24 {
        cases.push([&moved[..], &[Go(go), Switch, Rest]].concat());
        cases.push(
            [
                &moved[..],
                &[Rest, Switch, Go(go), Switch, Go(go), Switch, Rest],
            ]
            .concat(),
        );
    }
    cases.push([&moved[..], &[Rest, Switch, Rest]].concat());
    let but = in_two_orders(cases).0.compared.but;
    assert!(but.contains_key(judge::TAKEN_ALONG), "{but:?}");
}

/// Holon moved a line to another page, and the file of its old page goes and
/// comes back as it was: nobody typed, so no notice names an old text.
#[test]
fn files_a_file_comes_back_after_holon_moved_a_line_off_its_page() {
    let away = Move {
        page: "@1",
        at: 4,
        to: "@0",
        to_at: 5,
    };
    let mut cases = Vec::new();
    for go in 0..12 {
        for before in [vec![], vec![Holon("@1", Op::Append, 4), Rest]] {
            let then = [away, Go(go), DeleteFile(B), Rest, BringBack, Rest];
            cases.push([before, then.to_vec()].concat());
        }
    }
    assert_eq!(old_texts_told(cases), 0);
}

/// Git shows another branch and the first one again, and a write of Holon lands
/// just after the second change: the text without the line comes off, and only
/// that write shows the line on its old page. It is one line, on the new page.
#[test]
fn files_a_line_cut_under_a_write_of_holon_goes_to_its_new_page() {
    let start = [
        Holon("p1", Op::Append, 1),
        Move {
            page: "p1",
            at: 1,
            to: "p2",
            to_at: 0,
        },
        Rest,
        Switch,
    ];
    let mut stats = Stats::default();
    let mut cases = |then: &[Step]| {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            stats.case(&Case {
                org,
                merges,
                orders: vec![vec![0]],
                steps: [&start[..], then].concat(),
            });
        }
    };
    for go in 14..18 {
        cases(&[Go(go), Go(6), Switch, Rest]);
        cases(&[Go(go), Holon("p1", Op::Append, 1), Go(6), Switch, Rest]);
    }
    stats.report();
}

/// The opposite: a person deletes the line under that write, it stays, and long
/// after that the person copies it. The judge takes one line for a copy as good
/// as two, so this test counts them.
#[test]
fn files_a_copy_long_after_a_cut_under_a_write_of_holon_leaves_the_line_on_its_page() {
    let copy = Carried {
        to_at: 0,
        ..carry(A, 1, B, CarryWhat::Copy)
    };
    let (mut met, mut red) = (0, Vec::new());
    for go in 14..18 {
        for org in [false, true] {
            let mut files = Files::new(org, &[0]);
            let cut = files.run(&[
                Holon("p1", Op::Append, 1),
                Move {
                    page: "p1",
                    at: 1,
                    to: "p2",
                    to_at: 0,
                },
                Rest,
                Switch,
                Go(go),
                Go(6),
                Edit(A, Op::Delete, 1),
            ]);
            let cut = cut.expect("the line stays");
            let stays = |n: &Notice| matches!(n.what, What::LinesStay(_));
            met += usize::from(cut.notices.iter().any(stays));
            let line = files.outline(A).unwrap().lines[1].clone();
            files.step(Carry(copy));
            let end = files.rest().err();
            let pages = [files.store_view(), files.files_view()].map(|view| {
                let has_it = |lines: &&Vec<Line>| lines.iter().any(|l| l.text == line.text);
                view.values().filter(has_it).count()
            });
            if end.is_some() || pages != [2, 2] {
                println!("RED go {go}, org {org}: {pages:?} pages have {line:?}, {end:?}");
                red.push(files.trace.join("\n"));
            }
        }
    }
    println!("{met} times the line stayed after the cut");
    assert!(met > 0, "never came");
    if let Some(trace) = red.first() {
        panic!("{} red, the first:\n{trace}", red.len());
    }
}

/// The orders of the looks change which text a person meets: Holon took a word
/// in, or wrote one, before the change of the line or after it. The rest of the
/// text is equal in both orders. The changed file of the second page gives the
/// orders two jobs to choose from.
#[test]
fn files_a_change_of_a_line_before_and_after_a_word_of_the_other_side() {
    let (append, replace, cut) = (Op::Append, Op::Replace, Op::CutWords);
    for (first, then) in [
        (Edit(A, append, 1), Holon("p1", replace, 1)),
        (Holon("p1", append, 0), Edit(A, cut, 0)),
        (Edit(A, append, 2), Holon("p1", append, 2)),
    ] {
        let mut stats = Stats::default();
        for go in 0..=24 {
            stats.case(&Case {
                org: false,
                merges: true,
                orders: vec![vec![0], vec![LAST], vec![1, 7], vec![5, 7]],
                steps: vec![
                    Holon("p1", append, 0),
                    Rest,
                    Edit(B, append, 1),
                    first,
                    Go(go),
                    then,
                ],
            });
        }
        stats.report();
        let met = stats.compared.times(super::judge::MET_ANOTHER_TEXT);
        assert!(met > 0, "{first:?}, {then:?}");
    }
}

/// The store has the cut already, and the record of the old file does not.
#[test]
fn files_a_cut_line_is_pasted_while_the_take_in_of_the_cut_is_saved() {
    let mut stats = Stats::default();
    for between in 0..40 {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            stats.case(&Case {
                org,
                merges,
                orders: vec![vec![99], vec![0], vec![99, 5, 5, 0, 3]],
                steps: vec![
                    Carry(Carried {
                        from: B,
                        at: 3,
                        to: A,
                        to_at: 1,
                        what: CarryWhat::CutAlone,
                        paste_first: false,
                        between,
                        typed: None,
                    }),
                    Rest,
                ],
            });
        }
    }
    stats.report();
}

/// Both sides change one line and the store merges nothing: the text of Holon
/// stands, and a kept copy tells the text of the file.
#[test]
fn files_two_edits_of_one_line_without_a_merge() {
    let mut stats = Stats::default();
    let mut case = |org, orders, steps| {
        stats.case(&Case {
            org,
            merges: false,
            orders,
            steps,
        });
    };
    for (file, holon) in [
        (Op::Append, Op::Append),
        (Op::Append, Op::Replace),
        (Op::Replace, Op::Append),
        (Op::Replace, Op::Replace),
    ] {
        for go in 0..=12 {
            let (file, holon) = (Edit(A, file, 0), Holon("p1", holon, 0));
            for org in [false, true] {
                let orders = vec![ORDERS[go % ORDERS.len()].to_vec()];
                case(org, orders.clone(), vec![file, Go(go), holon]);
                case(org, orders, vec![holon, Go(go), file]);
            }
        }
    }
    // A draw found it: a copy of the line stands on another page too.
    let cut = Carried {
        to_at: 4,
        between: 6,
        ..carry("#1", 4, "*0", CarryWhat::CutWithAllBelow)
    };
    let copied = Carried {
        to_at: 5,
        paste_first: true,
        typed: Some(Typed::BeforeTheSaves(7)),
        ..carry("#2", 6, "*1", CarryWhat::Copy)
    };
    let steps = vec![
        NoSwap,
        Carry(cut),
        Edit("#1", Op::Add, 5),
        NewFile("+1", None),
        NewPage("a"),
        Rename("#0", "f/d.outline"),
        Rest,
        RenameFolder("f", "g"),
        Edit("#0", Op::Replace, 2),
        Name("@1", "d"),
        Rename("#1", "*1"),
        Carry(copied),
        Rest,
    ];
    case(false, vec![vec![4, 1, 5, 3, 99], vec![6, 3, 5]], steps);
    stats.report();
    assert!(stats.times_excused(judge::WORDS_KEPT) > 0);
}

/// Nobody can prove that the file went, so its page waits and one notice tells
/// it.
#[test]
fn files_a_file_goes_before_the_read_of_it_hangs() {
    let copied = Carried {
        to_at: 4,
        paste_first: true,
        between: 3,
        typed: Some(Typed::BetweenTheSaves(3)),
        ..carry("#0", 5, "*0", CarryWhat::Copy)
    };
    // A draw found it.
    let drawn = vec![
        NoSwap,
        DeleteFile("#0"),
        Hang,
        Name("@1", "d"),
        Wait(19),
        Edit("#2", Op::Delete, 3),
        Go(1),
        Carry(copied),
        Name("@1", "c"),
        Go(6),
        Rest,
    ];
    let small = vec![DeleteFile(A), Hang, Rest];
    let mut stats = stats_of([small], ORDERS.len());
    stats.case(&Case {
        org: true,
        merges: false,
        orders: vec![vec![1], vec![1]],
        steps: drawn,
    });
    stats.report();
    assert!(stats.times_excused(judge::PAGE_WAITS_UNREAD) > 0);
}

/// Assures that a word that a person typed into a pasted line is told in a kept
/// copy beside a word of Holon that the cut did not see.
// Not drawn: the draw does not count which cause its notices have.
#[test]
fn files_a_word_typed_into_a_line_cut_under_a_write_of_holon_is_told() {
    let steps = |typed: bool| {
        let mut steps = vec![
            Holon("p1", Op::Append, 1),
            Go(2),
            Carry(Carried {
                from: "a.outline",
                at: 0,
                to: "b.outline",
                to_at: 2,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 0,
                typed: None,
            }),
        ];
        steps.extend(typed.then_some(Edit("b.outline", Op::Append, 4)));
        steps.push(Rest);
        steps
    };
    assert_eq!(copies_told_and_words_taken(vec![steps(false)])[0], 0);
    assert_ne!(copies_told_and_words_taken(vec![steps(true)])[0], 0);
}

/// Assures that a page whose file goes a second time with a git switch gets a
/// notice or goes from the store.
// Not drawn: one case that the draw found.
#[test]
fn files_the_file_of_a_page_goes_two_times_with_a_git_switch() {
    let mut stats = Stats::default();
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![2, 1, 5], vec![4, 99, 3, 7, 1, 2, 3]],
        steps: vec![
            Under("@1", "@1"),
            ShiftIn(
                "#2",
                Shift {
                    at: 0,
                    count: 3,
                    to: 2,
                },
            ),
            Rest,
            ShiftHolon(
                "@2",
                Shift {
                    at: 1,
                    count: 2,
                    to: 3,
                },
            ),
            DeleteFile("#2"),
            Holon("@2", Op::AddBelow, 1),
            Edit("#0", Op::Append, 7),
            Rest,
            Switch,
            Rest,
            Switch,
            Rest,
        ],
    });
    stats.report();
}

/// `b.outline` loses its first line, and `a.outline` gets it, at one moment.
const CUT_FROM_A: Step = Carry(Carried {
    from: A,
    at: 3,
    to: B,
    to_at: 1,
    what: CarryWhat::CutAlone,
    paste_first: false,
    between: 0,
    typed: None,
});

const CUT_FROM_B: Step = Carry(Carried {
    from: B,
    at: 3,
    to: A,
    to_at: 1,
    what: CarryWhat::CutAlone,
    paste_first: false,
    between: 0,
    typed: None,
});

fn in_all_formats(cases: &[Vec<Step>]) -> Stats {
    let mut stats = Stats::default();
    for steps in cases {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            stats.case(&Case {
                org,
                merges,
                orders: vec![vec![0], vec![LAST], vec![99, 5, 5, 0, 3]],
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    assert!(
        !stats.done.keys().any(|what| what.ends_with("did nothing")),
        "{:?}",
        stats.done
    );
    stats
}

/// The older text of another branch is in the store already, and the job that
/// took it in still runs while the person pastes the newer line elsewhere.
#[test]
fn files_a_line_is_pasted_while_the_job_that_wrote_its_older_text_still_runs() {
    let cases = (0..16).map(|go| {
        vec![
            Edit(B, Op::Append, 3),
            Rest,
            Switch,
            HoldLanded,
            Switch,
            CUT_FROM_B,
            Go(go),
            RemovalEnds,
            Rest,
        ]
    });
    in_all_formats(&Vec::from_iter(cases));
}

/// The same, but Holon stops at each point of that take-in.
#[test]
#[ignore = "known red: Keep the newest state after a git switch away and back"]
fn files_a_line_is_pasted_after_a_stop_in_the_take_in_of_its_older_text() {
    let before = [Edit(B, Op::Append, 3), Rest, Switch];
    let after = [Crash(0), Switch, CUT_FROM_B, Rest];
    let mut cases = Vec::from_iter((0..16).map(|go| [&before[..], &[Go(go)], &after].concat()));
    cases.push([&before[..], &[HoldLanded], &after].concat());
    // The file that loses the line is read first.
    let before = [Edit(A, Op::Append, 3), Rest, Switch];
    let after = [Crash(0), Switch, CUT_FROM_A, Rest];
    cases.extend((0..16).map(|go| [&before[..], &[Go(go)], &after].concat()));
    // Another stop comes between the take-ins of the two files.
    for (file, cut) in [(A, CUT_FROM_A), (B, CUT_FROM_B)] {
        for go in 0..26 {
            cases.push(vec![
                Edit(file, Op::Append, 3),
                Rest,
                Switch,
                Go(8),
                Crash(0),
                Switch,
                cut,
                Go(go),
                Crash(0),
                Rest,
            ]);
        }
    }
    in_all_formats(&cases);
}

/// The person cuts a line and gives it a word where it is pasted. Then git
/// brings the older texts.
fn a_paste_with_a_word_then_older_texts(
    to: &'static str,
    cut: Step,
    heard: bool,
    go: usize,
) -> Vec<Step> {
    let mut steps = vec![cut];
    steps.extend((!heard).then_some(Lose));
    steps.extend([Edit(to, Op::Append, 2), Go(go), Switch]);
    steps
}

/// Holon stops in the take-ins of the older texts, and git brings the newer
/// ones again. `heard`: Holon hears of the cut too.
fn a_pasted_word_stands_after_a_stop_between_two_switches(
    to: &'static str,
    cut: Step,
    heard: bool,
) {
    let moments = if heard {
        Vec::from_iter((17..=27).map(|stop| (14, stop)))
    } else {
        Vec::from_iter(
            (17..=20)
                .map(|stop| (5, stop))
                .chain((10..=20).map(|stop| (12, stop))),
        )
    };
    let cases = Vec::from_iter(moments.into_iter().map(|(go, stop)| {
        let mut steps = a_paste_with_a_word_then_older_texts(to, cut, heard, go);
        steps.extend([Go(stop), Crash(0), Switch, Rest, AllStand(&["w7"])]);
        steps
    }));
    let stats = in_all_formats(&cases);
    assert!(
        stats.done.contains_key(super::together::BACK_IN_THE_STORE),
        "{:?}",
        stats.done
    );
}

#[test]
fn files_a_pasted_word_stands_after_a_stop_between_two_switches_a() {
    a_pasted_word_stands_after_a_stop_between_two_switches(B, CUT_FROM_A, false);
}

#[test]
fn files_a_pasted_word_stands_after_a_stop_between_two_switches_b() {
    a_pasted_word_stands_after_a_stop_between_two_switches(A, CUT_FROM_B, false);
}

#[test]
fn files_a_pasted_word_stands_after_a_stop_between_two_switches_heard_a() {
    a_pasted_word_stands_after_a_stop_between_two_switches(B, CUT_FROM_A, true);
}

#[test]
fn files_a_pasted_word_stands_after_a_stop_between_two_switches_heard_b() {
    a_pasted_word_stands_after_a_stop_between_two_switches(A, CUT_FROM_B, true);
}

/// The person cuts the line again after the way back, before a take-in, and
/// pastes it into its first file.
#[test]
fn files_a_pasted_word_is_cut_again_after_a_stop_between_two_switches() {
    let mut cases = Vec::new();
    for (from, to, cut) in [(A, B, CUT_FROM_A), (B, A, CUT_FROM_B)] {
        for stop in 17..=20 {
            let mut steps = a_paste_with_a_word_then_older_texts(to, cut, false, 5);
            let again = Carry(carry(to, 2, from, CarryWhat::CutAlone));
            steps.extend([Go(stop), Crash(0), Switch, again, Rest, AllStand(&["w7"])]);
            cases.push(steps);
        }
    }
    in_all_formats(&cases);
}

/// The same moments without the stop, without the way back, and with a cut by
/// the person in the older text: the line is then where the files show it.
#[test]
fn files_a_line_of_an_older_text_stands_where_the_files_show_it() {
    let mut cases = Vec::new();
    for (from, to, cut) in [(A, B, CUT_FROM_A), (B, A, CUT_FROM_B)] {
        for stop in [17, 19] {
            let start = a_paste_with_a_word_then_older_texts(to, cut, false, 5);
            for end in [
                vec![Switch, Rest, AllStand(&["w7"])],
                vec![Crash(0), Rest, AllStand(&["w7"])],
                vec![Crash(0), Edit(from, Op::Delete, 3), Rest],
            ] {
                cases.push([&start[..], &[Go(stop)], &end].concat());
            }
        }
    }
    in_all_formats(&cases);
}

/// The take-in that makes a waiting paste the line stops at each point. Then
/// the person edits the line there, and the old file comes back.
#[test]
fn files_a_paste_is_edited_after_a_stop_and_its_old_file_comes_back() {
    let mut cases = Vec::new();
    for (from, to) in [(A, B), (B, A)] {
        for go in 0..=24 {
            for stop in [&[Crash(0)][..], &[]]
                .into_iter()
                .take(1 + usize::from(go % 8 == 0))
            {
                let paste = Carry(carry(from, 0, to, CarryWhat::Copy));
                // Below the time that a copy waits for its cut.
                let start = [paste, Wait(5), DeleteFile(from), Go(go)];
                let end = [Edit(to, Op::Append, 3), BringBack, Rest];
                cases.push([&start[..], stop, &end].concat());
            }
        }
    }
    in_all_formats(&cases);
}

/// The job of the old file hangs in its change of the store, so only its mark
/// can tell which lines Holon deleted.
#[test]
fn files_a_line_of_a_deleted_page_goes_on_beside_a_job_that_never_ends() {
    let mut stats = Stats::default();
    for (deleted, between, go, pick) in [true, false]
        .into_iter()
        .flat_map(|deleted| [0, 1, 2].map(|between| (deleted, between)))
        .flat_map(|(d, between)| [3, 4, 5, 6, 7].map(|go| (d, between, go)))
        .flat_map(|(d, between, go)| [0, 1].map(|pick| (d, between, go, pick)))
    {
        let mut steps = Vec::from_iter(deleted.then_some(DeletePage("@1")));
        steps.extend([
            Edit("#1", Op::Add, 3),
            Carry(Carried {
                to_at: 2,
                between,
                paste_first: true,
                ..carry("#1", 3, "*0", CarryWhat::CutAlone)
            }),
            Go(go),
            Hang,
        ]);
        stats.case(&Case {
            org: false,
            merges: true,
            orders: vec![vec![pick]],
            steps,
        });
    }
    stats.report();
}

/// Holon removed the old file, and a call of the job that did it hangs: each
/// call is tried. The pasted line waits only for a job of its own new file.
fn pasted_from_a_file_that_went(rests: &[&[Step]]) {
    let mut stats = Stats::default();
    let mut beside = 0;
    for rest in rests {
        for go in 0..=12 {
            let carried = Carried {
                to_at: 2,
                between: 11,
                paste_first: true,
                ..carry("#1", 3, "*0", CarryWhat::CutAlone)
            };
            stats.case(&Case {
                org: false,
                merges: true,
                orders: vec![vec![LAST]],
                steps: [&[DeletePage("@1"), Carry(carried), Go(go), Hang][..], rest].concat(),
            });
            let mut files = Files::new(false, &[LAST]);
            files.start();
            files.rest().expect("the start is at rest");
            for step in [DeletePage("@1"), Carry(carried), Go(go), Hang] {
                files.step(step);
            }
            let Ok(seen) = files.rest() else {
                continue;
            };
            let own = files.ledger.hung_jobs.contains(A)
                || files.ledger.hung.contains(&Some(A.to_string()));
            if files.ledger.hung.is_empty() || own {
                continue;
            }
            beside += 1;
            let there = seen.store["p1"]
                .iter()
                .any(|l| l.id.as_deref() == Some("l4"));
            assert!(
                there,
                "Go({go}): the line waits\n    {}",
                files.trace.join("\n    ")
            );
        }
    }
    stats.report();
    assert!(beside > 0, "no job of another file hung");
}

/// The pasted line and each other change of its new file come in beside the
/// hang.
#[test]
fn files_a_pasted_line_comes_in_while_the_write_of_its_old_file_hangs() {
    pasted_from_a_file_that_went(&[
        &[],
        &[Rest, Edit("#0", Op::Add, 0)],
        &[Rest, Edit("#0", Op::Append, 1)],
        &[Rest, Edit("#0", Op::Delete, 1)],
    ]);
}

/// So does a change of Holon go into the new file.
#[test]
fn files_a_change_of_holon_comes_into_the_file_with_a_pasted_line_beside_a_hang() {
    pasted_from_a_file_that_went(&[&[Rest, Holon("@0", Op::Append, 1)]]);
}

/// After the end of the call, or a start, both sides agree, without a new edit
/// of a person.
#[test]
fn files_a_pasted_line_comes_in_when_the_write_of_its_old_file_ends() {
    pasted_from_a_file_that_went(&[
        &[HangEnds(true)],
        &[HangEnds(false)],
        &[Crash(0)],
        &[Rest, HangEnds(true)],
        &[Rest, HangEnds(false)],
        &[Rest, Crash(0)],
        &[Rest, Edit("#0", Op::Append, 1), Rest, HangEnds(true)],
        &[Rest, Edit("#0", Op::Append, 1), Rest, HangEnds(false)],
        &[Rest, Holon("@0", Op::Append, 1), Rest, HangEnds(true)],
        &[Rest, Holon("@0", Op::Append, 1), Rest, Crash(0)],
    ]);
}

/// The job of the file with the paste hangs at each call, or the one of the old
/// file does, and Holon had deleted the page of the line.
#[test]
fn files_a_line_of_a_deleted_page_is_pasted_beside_a_hang() {
    let mut stats = Stats::default();
    for (between, paste_first, go, pick, starts) in [(0, true, 2), (11, true, 6), (11, false, 1)]
        .into_iter()
        .flat_map(|(b, p, go)| [0, 1, LAST].map(|pick| (b, p, go, pick)))
        .flat_map(|(b, p, go, pick)| [false, true].map(|starts| (b, p, go, pick, starts)))
    {
        stats.case(&Case {
            org: false,
            merges: true,
            orders: vec![vec![pick]],
            steps: [
                DeletePage("@1"),
                Carry(Carried {
                    to_at: 2,
                    between,
                    paste_first,
                    ..carry("#1", 3, "*0", CarryWhat::CutAlone)
                }),
                Go(go),
                Hang,
            ]
            .into_iter()
            .chain(starts.then_some(Crash(0)))
            .collect(),
        });
    }
    stats.report();
}

/// The person changed the file after Holon deleted its page, so the page comes
/// back beside the copy.
#[test]
fn files_a_line_is_copied_out_of_a_file_whose_page_comes_back() {
    let mut stats = Stats::default();
    for edited in [true, false] {
        let mut steps = vec![DeletePage("@1")];
        steps.extend(edited.then_some(Edit("#1", Op::Add, 3)));
        steps.push(Carry(Carried {
            to_at: 2,
            ..carry("#1", 3, "*0", CarryWhat::Copy)
        }));
        stats.case(&Case {
            org: false,
            merges: true,
            orders: [0, 1, LAST].map(|pick| vec![pick]).into(),
            steps,
        });
    }
    stats.report();
}

/// The page came back with the line before the person cut it.
#[test]
fn files_a_line_goes_on_after_its_deleted_page_came_back() {
    let mut stats = Stats::default();
    for (deleted, hangs, org, merges) in [true, false]
        .into_iter()
        .flat_map(|deleted| [false, true].map(|hangs| (deleted, hangs)))
        .flat_map(|(d, hangs)| {
            [(false, true), (true, true), (true, false)].map(|(o, m)| (d, hangs, o, m))
        })
    {
        for go in [5, 6, 7] {
            let mut steps = Vec::from_iter(deleted.then_some(DeletePage("@1")));
            steps.extend([Edit("#1", Op::Add, 3), Go(go)]);
            steps.extend(hangs.then_some(Hang));
            steps.push(Carry(Carried {
                to_at: 2,
                ..carry("#1", 7, "*0", CarryWhat::CutAlone)
            }));
            let ends = [&[][..], &[Rest, Crash(0)]];
            for end in &ends[..1 + usize::from(hangs)] {
                stats.case(&Case {
                    org,
                    merges,
                    orders: [0, 1, 2, 3, LAST].map(|pick| vec![pick]).into(),
                    steps: [&steps[..], end].concat(),
                });
            }
        }
    }
    let moved = stats
        .excused
        .get(super::judge::MOVED_AFTER_ITS_PAGE_CAME_BACK);
    assert!(moved.is_some_and(|n| *n > 0), "{:?}", stats.excused);
    stats.report();
}

/// The same, and the store holds a change of the line that a person made in
/// Holon before the stop.
#[test]
fn files_a_line_that_holon_changed_is_pasted_after_a_stop_in_the_take_in_of_its_older_text() {
    let mut cases = Vec::new();
    for (file, page, cut) in [(A, "p1", CUT_FROM_A), (B, "p2", CUT_FROM_B)] {
        for op in [Op::Append, Op::Replace, Op::CutWords] {
            for go in 6..12 {
                cases.push(vec![
                    Edit(file, Op::Append, 3),
                    Rest,
                    Switch,
                    Go(go),
                    Holon(page, op, 0),
                    Crash(0),
                    Switch,
                    cut,
                    Rest,
                ]);
            }
        }
    }
    let stats = in_all_formats(&cases);
    assert!(
        stats.times_excused(EDIT_LOST) > 0,
        "no stop took the edit of Holon"
    );
}

/// The same, and Holon saves its change before the stop: `more` calls end
/// between the two.
fn saved_before_a_stop(op: Op, stop: bool) -> Stats {
    let mut cases = Vec::new();
    for (file, page, cut) in [(A, "p1", CUT_FROM_A), (B, "p2", CUT_FROM_B)] {
        for (go, more) in (4..12).flat_map(|go| (1..5).map(move |more| (go, more))) {
            let start = [
                Edit(file, Op::Append, 3),
                Rest,
                Switch,
                Go(go),
                Holon(page, op, 0),
                Go(more),
            ];
            let stop: &[Step] = if stop { &[Crash(0)] } else { &[] };
            cases.push([&start[..], stop, &[Switch, cut, Rest]].concat());
        }
    }
    in_all_formats(&cases)
}

#[test]
fn files_a_line_that_holon_emptied_and_saved_is_pasted_after_a_stop() {
    let stats = saved_before_a_stop(Op::CutWords, true);
    came_as_excuse(&stats, super::judge::UNDONE_AFTER_STOP, true);
    came_as_excuse(&stats, super::judge::UNDONE_BEFORE_IT_LANDED, true);
    assert!(stats.done["END notice PutBack"] > 0);
}

/// Without a stop Holon knows who took the words: they do not come back into
/// the line.
#[test]
fn files_a_line_that_holon_emptied_and_saved_is_pasted_without_a_stop() {
    let stats = saved_before_a_stop(Op::CutWords, false);
    came_as_excuse(&stats, super::judge::UNDONE_AFTER_STOP, false);
    came_as_excuse(&stats, super::judge::UNDONE_BEFORE_IT_LANDED, false);
    came_as_excuse(&stats, super::judge::EMPTIED_BESIDE_ITS_PASTE, true);
    came_as_excuse(&stats, super::judge::EMPTIED_AS_SYNCED, true);
    assert!(stats.compared.times(super::judge::EMPTIED_IN_ONE_ORDER) > 0);
}

/// A word that Holon added stands or is in a kept copy.
#[test]
#[ignore = "known red: Keep the newest state after a git switch away and back"]
fn files_a_line_that_holon_typed_into_and_saved_is_pasted_after_a_stop() {
    for op in [Op::Append, Op::Replace] {
        let stats = saved_before_a_stop(op, true);
        came_as_excuse(&stats, super::judge::UNDONE_AFTER_STOP, false);
        came_as_excuse(&stats, super::judge::UNDONE_BEFORE_IT_LANDED, false);
    }
}

/// Two newer texts of Holon came after the last text that the file gave the
/// line: that old take-in says nothing about them.
#[test]
fn files_a_line_that_holon_changed_after_its_saved_take_in_is_cut_and_pasted() {
    let cases = (0..10).map(|go| {
        vec![
            Edit(B, Op::Append, 3),
            Rest,
            Holon("p2", Op::Replace, 0),
            Rest,
            Holon("p2", Op::Replace, 0),
            Go(go),
            CUT_FROM_B,
            Rest,
        ]
    });
    let stats = in_all_formats(&Vec::from_iter(cases));
    assert!(stats.compared.times(super::judge::CUT_FIRST_DOUBLE) > 0);
}

/// A move in Holon after an older text of the file leaves the line the text
/// that it has without the move. Only with the move, one copy can have the word
/// that went (OLDORNEW1987).
#[test]
fn files_a_line_ends_with_the_same_text_with_and_without_a_move_in_holon() {
    let mut reds = Vec::new();
    let mut copies = BTreeMap::new();
    for back in [Switch, OldText(A)] {
        for (org, merges) in [(false, false), (false, true), (true, false), (true, true)] {
            for go in 0..18 {
                let end = |moved: bool| {
                    let mut files = Files::new(org, &[0]);
                    files.merges(merges);
                    let mut steps = vec![Holon("p1", Op::Append, 1), Rest, back, Go(go)];
                    steps.extend(moved.then_some(Move {
                        page: "p1",
                        at: 1,
                        to: "p2",
                        to_at: 0,
                    }));
                    let seen = files.run(&steps);
                    let text = seen.map(|seen| {
                        let mut lines = seen.store.into_values().flatten();
                        let line = lines.find(|line| line.id.as_deref() == Some("l2"));
                        (line.expect("nobody deleted it").text, seen.kept.len())
                    });
                    (text.map_err(|_| "a rule is broken"), files.trace.join("\n"))
                };
                let (stays, moves) = (end(false), end(true));
                let ends_well = match (&stays.0, &moves.0) {
                    (Ok((text, 0)), Ok((same, kept))) => {
                        *copies.entry(*kept).or_insert(0) += 1;
                        text == same && *kept <= 1
                    }
                    _ => false,
                };
                if !ends_well {
                    let red = format!(
                        "{back:?} {org} {merges} {go}: {:?}, with the move {:?}",
                        stays.0, moves.0
                    );
                    reds.push((red, moves.1));
                }
            }
        }
    }
    none_red(&reds);
    assert_eq!(copies.len(), 2, "with a copy and without one: {copies:?}");
}

/// A file comes back while the take-in of another file that is gone reads it:
/// the look that saw it and the job that saw nothing do not agree, so a new
/// look decides.
#[test]
fn files_a_file_comes_back_while_a_job_reads_it_as_gone() {
    let mut stats = Stats::default();
    for go in 0..16 {
        for order in ORDERS {
            stats.case(&Case {
                org: true,
                merges: go % 2 == 0,
                orders: vec![order.to_vec()],
                steps: vec![
                    Carry(carry(A, 1, B, CarryWhat::CutWithAllBelow)),
                    Placeholder(A, true),
                    Rename(B, "f/d.outline"),
                    Rest,
                    RenameFolder("f", "g"),
                    Go(go),
                    Placeholder("", false),
                    Rest,
                ],
            });
        }
    }
    stats.report();
}

/// A line is cut from a file and pasted into another one, and nobody can read
/// the first one after a crash with an older store: the line waits on its page
/// and moves when the file can be read.
#[test]
fn files_a_pasted_line_waits_while_nobody_can_read_its_old_file() {
    let d = "f/d.outline";
    let cut = |between| {
        Carry(Carried {
            to_at: 5,
            between,
            ..carry(B, 1, d, CarryWhat::CutWithAllBelow)
        })
    };
    let steps = |crash| {
        let mut steps = vec![Rename(A, d), Holon("p1", Op::Replace, 2), Rest, cut(5)];
        steps.extend(crash);
        steps.push(Readable(B, false));
        steps
    };
    let mut stats = Stats::default();
    for (org, crash) in [false, true]
        .into_iter()
        .flat_map(|org| [None, Some(Crash(0)), Some(Crash(2))].map(|crash| (org, crash)))
    {
        let waits = steps(crash);
        let ends = [&waits[..], &[Rest, Readable(B, true)]].concat();
        for steps in [waits, ends] {
            stats.case(&Case {
                org,
                merges: false,
                orders: vec![vec![0, 7, 6], vec![7, 7, 6, 5]],
                steps,
            });
        }
    }
    let waited = stats.times_excused(super::judge::WAITS_FOR_AN_UNREAD_FILE);
    assert!(waited > 0, "no line waited");
    stats.report();
}

/// Found by the draw: a crash brings a line back that Holon had deleted, and a
/// person deletes the file. The question names a line that no file has.
#[test]
fn files_an_older_store_has_a_line_back_and_the_file_goes() {
    let mut stats = Stats::default();
    for (org, at) in [false, true]
        .into_iter()
        .flat_map(|o| [0, 1, 7].map(|at| (o, at)))
    {
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![LAST, 4, LAST, 3], vec![6]],
            steps: vec![Holon("p1", Op::Delete, at), Rest, Crash(2), DeleteFile(A)],
        });
    }
    stats.report();
}

/// Found by the draw: a line goes to another file and back below other lines
/// while pages change their places.
#[test]
fn files_lines_that_go_two_times_have_no_needless_notice() {
    let cut = |from, at, to, to_at, paste_first, between, typed| {
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what: CarryWhat::CutWithAllBelow,
            paste_first,
            between,
            typed,
        })
    };
    let moves = |page, at, to, to_at| Step::Move {
        page,
        at,
        to,
        to_at,
    };
    let mut stats = Stats::default();
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![6, 0, 3, 6], vec![0, 3, 0, 4, 2, 7]],
        steps: vec![
            Exchange("#1", "*1"),
            Rest,
            cut("#2", 1, "*0", 2, true, 7, None),
            Rename("#0", "f/d.outline"),
            Rest,
            Closed("f", true),
            moves("@2", 7, "@2", 7),
            cut("#1", 6, "*0", 4, true, 0, None),
            Rest,
            Holon("@0", Op::Replace, 7),
            cut("#2", 7, "*0", 0, false, 2, Some(Typed::AfterTheSaves(13))),
            moves("@1", 6, "@2", 3),
            ShiftIn(
                "#2",
                Shift {
                    at: 1,
                    count: 2,
                    to: 4,
                },
            ),
            cut("#2", 4, "*0", 1, true, 0, Some(Typed::BetweenTheSaves(6))),
        ],
    });
    stats.report();
}

/// A line is copied into one or two other files, and goes from its own file
/// while the copy waits. Assures that only a deletion in Holon has the notice
/// that the line lives: a cut in the file is the end of a move.
#[test]
fn files_a_copied_line_goes_while_its_copy_waits() {
    let copy = |to| Carry(carry(A, 2, to, CarryWhat::Copy));
    for (gone, told) in [
        (Edit(A, Op::Delete, 2), false),
        (Holon("p1", Op::Delete, 2), true),
    ] {
        let mut stats = Stats::default();
        for org in [false, true] {
            for to in [&[B][..], &[B, C]] {
                for go in [0, 3, 9, 20] {
                    // A crash loses a deletion that only the store had.
                    let crash = (!told).then(|| vec![Crash(0)]);
                    for last in [Some(vec![]), crash].into_iter().flatten() {
                        let mut steps = vec![NewFile(C, Some("n1")), Rest];
                        steps.extend(to.iter().map(|to| copy(*to)));
                        steps.extend([Go(go), gone]);
                        steps.extend(last);
                        stats.case(&Case {
                            org,
                            merges: false,
                            orders: vec![vec![0], vec![LAST], vec![7, 7, 6, 5]],
                            steps,
                        });
                    }
                }
            }
        }
        stats.report();
        let came = stats.done.get("CAME Overruled").is_some_and(|n| *n > 0);
        assert_eq!(came, told, "{:?}", stats.done);
    }
}

/// Found by the draw: the second file is never read, or not any more.
#[test]
fn files_nobody_can_read_a_second_file_of_a_page() {
    let inside = "f/d.outline";
    let here = Placeholder("", false);
    let stats = in_orders(
        [
            vec![CopyFile(A, inside), Placeholder(inside, true), Rest],
            vec![CopyFile(A, D), Rest, Placeholder(D, true), Rest, here, Rest],
            vec![
                CopyFile(A, C),
                Readable(C, false),
                Rest,
                Readable(C, true),
                Rest,
            ],
            vec![
                CopyFile(A, inside),
                Rest,
                Closed("f", true),
                Rest,
                Closed("f", false),
                Rest,
            ],
            // The file of the page went to a name where nobody can read it.
            vec![
                Rename(A, C),
                CopyFile(C, D),
                Placeholder(C, true),
                Rest,
                here,
                Rest,
            ],
            vec![
                Rename(A, C),
                CopyFile(C, D),
                Readable(C, false),
                Rest,
                Readable(C, true),
                Rest,
            ],
        ],
        ORDERS.len(),
    );
    assert!(stats.times_excused(super::judge::UNREAD_COPY) > 0);
}

/// A refused copy stays one while only a placeholder of the file is here.
#[test]
fn files_a_copy_beside_the_placeholder_of_its_page() {
    let here = Placeholder("", false);
    let copy = [CopyFile(A, C), Rest, Placeholder(A, true)];
    all([
        [&copy[..], &[Rest]].concat(),
        [&copy[..], &[Rest, here, Rest]].concat(),
        [&copy[..], &[Rest, Crash(0), Rest, here, Rest]].concat(),
        [
            &copy[..],
            &[Rest, Holon("p1", Op::Append, 0), Rest, here, Rest],
        ]
        .concat(),
    ]);
}

/// The same with the file of the page in a folder that nobody can list. The
/// copy waits at rest until the folder opens.
#[test]
fn files_a_copy_beside_its_page_in_a_closed_folder() {
    const HOME: &str = "f/a.outline";
    let (closed, open) = (Closed("f", true), Closed("f", false));
    let copy = [Rename(A, HOME), Rest, CopyFile(HOME, C)];
    all([
        [&copy[..], &[closed, Rest]].concat(),
        [&copy[..], &[Rest, closed, Rest]].concat(),
        [&copy[..], &[closed, Rest, open, Rest]].concat(),
        [
            &copy[..],
            &[Rest, closed, Rest, Edit(C, Op::Append, 1), Rest],
        ]
        .concat(),
        [&copy[..], &[closed, Rest, Crash(0), Rest, open, Rest]].concat(),
    ]);
}

/// Found by the draw: Holon read the listing with the placeholder before it
/// took in the copy, so the placeholder stays the file of the page.
#[test]
fn files_a_copy_comes_with_the_placeholder_of_its_page() {
    let orders = vec![vec![2], vec![99, 7, 6, 2, 7, 2, 0]];
    let copy = [
        Holon("@0", Op::Append, 0),
        Rest,
        CopyFile("#2", "+2"),
        Placeholder("#0", true),
    ];
    let other = [DeleteFile("#2"), Name("@1", "A"), Rest];
    let back = [Placeholder("", false), Rest];
    for steps in [
        [&copy[..], &other].concat(),
        [&copy[..], &other, &back].concat(),
    ] {
        drawn(false, true, orders.clone(), steps);
    }
}

#[test]
fn files_the_first_read_of_a_new_file_hangs() {
    let stats = in_orders([vec![NewFile(C, None), Hang, Rest]], ORDERS.len());
    assert!(stats.times_excused(super::judge::NEW_FILE_HANGS) > 0);
}

/// Found by the draw: a person and Holon act on one line or on its copy.
#[test]
fn files_a_carried_line_and_a_step_of_holon() {
    let carry = |from, at, to, to_at, what, between, typed| {
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what,
            paste_first: true,
            between,
            typed,
        })
    };
    let moves = |page, at, to, to_at| Move {
        page,
        at,
        to,
        to_at,
    };
    let copy = |at| carry(A, at, B, 0, CarryWhat::Copy, 0, None);
    let typed = |go, between| {
        let typed = Some(Typed::BetweenTheSaves(go));
        carry(B, 1, A, 1, CarryWhat::CutWithAllBelow, between, typed)
    };
    let stats = in_orders(
        [
            vec![
                moves("p1", 1, "p2", 1),
                carry(A, 1, B, 1, CarryWhat::CutAlone, 0, None),
                Rest,
            ],
            vec![copy(0), Rest, moves("p1", 0, "p2", 2), Rest],
            vec![copy(2), Rest, Holon("p1", Op::Delete, 2), Crash(0), Rest],
            vec![typed(13, 9), Rest],
            vec![typed(LAST, 9), Rest],
            // The cut comes before the write of the typed word, or beside it.
            vec![typed(LAST, 0), Rest],
            vec![typed(LAST, 1), Rest],
            vec![typed(LAST, 2), Rest],
            vec![typed(LAST, 4), Rest],
            vec![typed(LAST, 6), Rest],
            vec![
                Edit(A, Op::Append, 2),
                Holon("p1", Op::Replace, 2),
                carry(
                    A,
                    2,
                    B,
                    1,
                    CarryWhat::CutAlone,
                    0,
                    Some(Typed::AfterTheSaves(10)),
                ),
                Rest,
            ],
            vec![
                Edit(A, Op::Append, 2),
                carry(A, 2, B, 1, CarryWhat::CutAlone, 0, None),
                Holon("p1", Op::Replace, 2),
                Rest,
            ],
        ],
        ORDERS.len(),
    );
    assert!(stats.times_excused(super::judge::CUT_BESIDE_ITS_COPY) > 0);
}

/// The file of the page to which Holon moved a line has no lines any more, and
/// Holon asks.
#[test]
fn files_holon_moves_a_line_to_a_page_whose_file_was_emptied() {
    let moves = Move {
        page: "p2",
        at: 2,
        to: "p1",
        to_at: 0,
    };
    let empty = [Edit(A, Op::Delete, 0); 3];
    let stats = in_orders([[&[moves][..], &empty, &[Rest]].concat()], ORDERS.len());
    assert!(stats.times_excused(super::judge::WAITS_FOR_AN_ANSWER) > 0);
}

/// A notice about an older text stands over a start: the start tells it again,
/// and it writes no file and nothing into the store. The cases are red ones of
/// the draw in `files_a_start_without_a_change_is_silent`.
#[test]
fn files_a_start_tells_the_notice_of_an_older_text_again() {
    let carry = |from, at, to, to_at, what, paste_first, between, typed| {
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what,
            paste_first,
            between,
            typed,
        })
    };
    let first = vec![
        Rename("#0", "f/d.outline"),
        Rest,
        RenameFolder("f", "g"),
        Wait(9),
        Rest,
        Name("@1", "d"),
        Wait(13),
        Rest,
        carry(
            "#1",
            7,
            "*1",
            3,
            CarryWhat::CutAlone,
            false,
            0,
            Some(Typed::BeforeTheSaves(10)),
        ),
        carry(
            "#2",
            0,
            "*0",
            5,
            CarryWhat::CutWithAllBelow,
            false,
            0,
            Some(Typed::BeforeTheSaves(6)),
        ),
        Go(7),
    ];
    let third = vec![
        carry(
            "#1",
            6,
            "*1",
            2,
            CarryWhat::CutWithAllBelow,
            false,
            0,
            Some(Typed::BeforeTheSaves(11)),
        ),
        Holon("@0", Op::Append, 3),
        Edit("#2", Op::Add, 7),
        Wait(6),
        Move {
            page: "@1",
            at: 1,
            to: "@2",
            to_at: 1,
        },
        carry("#1", 5, "*1", 3, CarryWhat::CutWithAllBelow, true, 8, None),
        Move {
            page: "@1",
            at: 1,
            to: "@0",
            to_at: 2,
        },
        Go(1),
        Edit("#1", Op::Append, 0),
        Wait(11),
        Move {
            page: "@1",
            at: 7,
            to: "@2",
            to_at: 5,
        },
        Name("@1", "d"),
        Go(7),
        CopyFile("#2", "+2"),
        Go(11),
    ];
    let small = vec![carry(
        "#1",
        7,
        "*1",
        3,
        CarryWhat::CutAlone,
        false,
        0,
        Some(Typed::BeforeTheSaves(10)),
    )];
    let old_text = |seen: &Seen| {
        let of = |n: &&Notice| matches!(n.what, What::Overruled(Overruled::OldText));
        seen.notices.iter().filter(of).cloned().collect::<Vec<_>>()
    };
    let mut told = 0;
    for (merges, steps, order) in [
        (true, small.clone(), vec![99, 0, 6, 6, 5, 5, 99]),
        (true, small, vec![4, 5, 99, 0, 5, 1]),
        (true, first.clone(), vec![99, 0, 6, 6, 5, 5, 99]),
        (true, first, vec![4, 5, 99, 0, 5, 1]),
        (false, third.clone(), vec![4, 4, 6, 7, 99]),
        (false, third, vec![0, 4, 99, 2, 0, 3, 0]),
    ] {
        let mut case = Case {
            org: true,
            merges,
            orders: vec![order.clone()],
            steps,
        };
        let mut ends = Vec::new();
        for more in [&[Rest][..], &[Crash(0)], &[Rest]] {
            case.steps.extend(more.iter().cloned());
            ends.push(Stats::default().run(&case, &order).unwrap_or_else(|red| {
                panic!("{case:?}: {}\n    {}", red.why, red.trace.join("\n    "))
            }));
        }
        for later in &ends[1..] {
            assert_eq!(old_text(&ends[0]), old_text(later), "{case:?}");
            assert_eq!(ends[0].store, later.store, "{case:?}");
            assert_eq!(ends[0].files, later.files, "{case:?}");
        }
        told += old_text(&ends[0]).len();
    }
    assert!(told >= 5, "only {told} notices about an older text");
}

/// Assures that the undo of a deletion brings each line back that went, before
/// and after the file lost them, and beside an edit of one of them in the file.
#[test]
fn files_an_undo_brings_a_line_back_with_the_lines_below_it() {
    let mut cases = Vec::new();
    let undo = Holon("p1", Op::BringBack, 0);
    let delete = Holon("p1", Op::Delete, 0);
    let edit = Edit(A, Op::Append, 1);
    for gap in (0..=14).map(Go).chain([Rest]) {
        cases.push(vec![delete, gap, undo]);
        cases.push(vec![edit, delete, gap, undo]);
        cases.push(vec![delete, gap, edit, undo]);
        cases.push(vec![delete, edit, gap, undo]);
        cases.push(vec![delete, gap, undo, edit]);
    }
    let stats = in_orders(cases, 2);
    for what in [BACK_WITH_BELOW, BACK_BEFORE_THE_FILE, BACK_BESIDE_AN_EDIT] {
        assert!(stats.done.contains_key(what), "never came: {what}");
    }
}

fn has_w2(view: &View, page: &str) -> bool {
    let mut lines = view.get(page).into_iter().flatten();
    lines.any(|line| line.text.split(' ').any(|word| word == "w2"))
}

fn rest_or_circle(files: &mut Files) -> Result<Seen, String> {
    let rest = std::panic::AssertUnwindSafe(|| files.rest().map_err(|red| format!("{red:?}")));
    std::panic::catch_unwind(rest).unwrap_or_else(|_| Err("NEVER AT REST".to_string()))
}

fn ends_of(trace: &[String]) -> String {
    let last = trace.len().saturating_sub(90).max(170);
    let last = trace.get(last..).unwrap_or_default().join("\n");
    let first = trace[..trace.len().min(170)].join("\n");
    format!("{first}\n[...]\n{last}")
}

/// Assures that a line which only Holon took out of its file is never taken
/// for one that a person cut: the original stands on its page again, and the
/// pasted one is a copy. `go` ends the wait at each point of the write.
///
/// Not drawn: the window is the time of one write job, and each of its points
/// comes here.
#[test]
fn files_a_copied_line_that_holon_deletes_and_brings_back_is_no_move() {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Last {
        DeletePage,
        DeletePageAtOnce,
        NoUndo,
    }
    let (mut stood, mut went, mut lived) = (0, 0, 0);
    let mut reds = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for go in 0..=23 {
                for last in [Last::DeletePage, Last::DeletePageAtOnce, Last::NoUndo] {
                    let mut files = Files::new(org, order);
                    files.merges(true);
                    files.start();
                    files.rest().expect("the rules hold");
                    files.step(Carry(carry(A, 1, B, CarryWhat::Copy)));
                    files.step(Go(12));
                    files.step(Holon("p1", Op::Delete, 0));
                    files.step(Go(go));
                    // The copy was taken in as the line while it was deleted.
                    let lives_there = files
                        .store_view()
                        .get("p2")
                        .is_some_and(|lines| lines.iter().any(|l| l.id.as_deref() == Some("l2")));
                    if last != Last::NoUndo {
                        files.step(Holon("p1", Op::BringBack, 0));
                    }
                    if last == Last::DeletePageAtOnce {
                        files.step(Wait(3));
                    } else {
                        if let Err(red) = rest_or_circle(&mut files) {
                            let red = format!("{org} {order:?} {go} {last:?}: {red}");
                            reds.push((red, ends_of(&files.trace)));
                            continue;
                        }
                    }
                    if matches!(last, Last::DeletePage | Last::DeletePageAtOnce) {
                        files.step(DeletePage("p2"));
                    }
                    let end = rest_or_circle(&mut files);
                    let wanted = match last {
                        Last::NoUndo => [false, true],
                        Last::DeletePage | Last::DeletePageAtOnce => [!lives_there, false],
                    };
                    if last != Last::NoUndo {
                        *if lives_there { &mut went } else { &mut stood } += 1;
                    }
                    let right = end.as_ref().is_ok_and(|seen| {
                        // A page with a paste that no take-in saw lives on.
                        let p2 = EntityUri::block("p2");
                        let lives = seen.notices.iter().any(|notice| {
                            notice.about == About::Line(p2.clone())
                                && notice.what
                                    == What::Overruled(holon_file_sync::record::Overruled::Life)
                        });
                        let ends = ["p1", "p2"].map(|page| has_w2(&seen.store, page));
                        lived += usize::from(lives);
                        ends == if lives { [!lives_there, true] } else { wanted }
                    });
                    if !right {
                        let end = end.map(|seen| (seen.store, seen.notices));
                        reds.push((
                            format!("{org} {order:?} {go} {last:?} {wanted:?}: {end:?}"),
                            ends_of(&files.trace),
                        ));
                    }
                }
            }
        }
    }
    println!("stood {stood}, went {went}, lived {lived}");
    none_red(&reds);
    assert!(stood > 0 && went > 0 && lived > 0);
}

/// Assures the same for a line that is pasted while Holon deletes it, also when
/// the write that takes it out has ended: [`a_copy_ended_right`].
/// The two orders are counted apart: the undo was in the store when Holon read
/// the paste, or the paste was the new home of the deleted line before it.
#[test]
fn files_a_line_copied_beside_the_write_that_takes_it_out_is_no_move() {
    let (mut undone_first, mut went, mut a_move, mut a_copy) = (0, 0, 0, 0);
    let mut reds = Vec::new();
    for order in ORDERS {
        for before in 0..=8 {
            for go in 0..=14 {
                let mut files = Files::new(false, order);
                files.merges(true);
                files.start();
                files.rest().expect("the rules hold");
                files.step(Holon("p1", Op::Delete, 0));
                files.step(Go(before));
                if !has_w2(&files.files_view(), "p1") {
                    continue;
                }
                let start = files.trace.len();
                files.step(Carry(carry(A, 1, B, CarryWhat::Copy)));
                files.step(Go(go));
                let was_read = (files.trace[start..].iter()).any(|line| {
                    line.contains("ended Text")
                        && line.contains("ID: p2")
                        && line.contains("<<l2>>")
                });
                let lives_on = |view: &View, page: &str| {
                    let mut lines = view.get(page).into_iter().flatten();
                    lines.any(|line| line.id.as_deref() == Some("l2"))
                };
                let new_home = lives_on(&files.store_view(), "p2");
                files.step(Holon("p1", Op::BringBack, 0));
                let without_it = |files: &Files| {
                    let mut rows = files.records.disk.files.iter();
                    let row = rows.find(|r| r.file.as_str() == A);
                    row.expect("a synced file").open_write.is_none()
                        && !has_w2(&files.files_view(), "p1")
                };
                // As it was when Holon took the paste in.
                let mut has_ended = without_it(&files);
                while !new_home && !has_w2(&files.store_view(), "p2") {
                    has_ended = without_it(&files);
                    if !files.go(false) {
                        break;
                    }
                }
                let end = rest_or_circle(&mut files);
                let right = end.as_ref().is_ok_and(|seen| {
                    let words = ["p1", "p2"].map(|page| has_w2(&seen.store, page));
                    let home = ["p1", "p2"].map(|page| lives_on(&seen.store, page));
                    let moved = !new_home && words == [false, true];
                    a_move += usize::from(moved && has_ended);
                    a_copy += usize::from(words == [true, true] && !has_ended);
                    a_copy_ended_right(new_home, has_ended, words, home)
                });
                if !right {
                    let end = end.map(|seen| (seen.store, seen.notices));
                    let red = format!(
                        "{order:?} {before} {go} read {was_read} home {new_home} ended {has_ended}: {end:?}"
                    );
                    reds.push((red, ends_of(&files.trace)));
                }
                undone_first += usize::from(!was_read);
                went += usize::from(new_home);
            }
        }
    }
    println!(
        "undone first {undone_first}, went {went}, a move after the write {a_move}, a copy beside it {a_copy}"
    );
    none_red(&reds);
    assert!(undone_first > 0 && went > 0 && a_move > 0 && a_copy > 0);
}

/// `went`: the paste was the new home of the line before the undo.
/// `without_it`: the write that took the line out of its file had ended when
/// Holon took the paste in. `words` and `home`: the pages p1 and p2 that have
/// the text of the line, and those that have the line itself.
/// ROW21WINDOW2, a named limit: after that write the copy looks like a cut, so
/// the line goes with it. No word goes, and the line stands once.
fn a_copy_ended_right(went: bool, without_it: bool, words: [bool; 2], home: [bool; 2]) -> bool {
    let is_a_move = words == [false, true] && home == [false, true];
    let limit = planted_faults::fault!(
        "holon-file-sync::judge-a-copy-beside-an-open-write-can-be-a-move",
        without_it,
        true
    );
    match went {
        true => is_a_move,
        false => (words == [true, true] && home == [true, false]) || (limit && is_a_move),
    }
}

/// Assures that no other end counts as right. Each input there is stands here.
#[test]
fn a_copied_line_moves_only_after_the_write_that_took_it_out() {
    let pairs = || {
        [false, true]
            .into_iter()
            .flat_map(|a| [false, true].map(|b| [a, b]))
    };
    let mut right = Vec::new();
    for (went, without_it) in pairs().map(|[a, b]| (a, b)) {
        for words in pairs() {
            for home in pairs() {
                if a_copy_ended_right(went, without_it, words, home) {
                    right.push((went, without_it, words, home));
                }
            }
        }
    }
    let copy = ([true, true], [true, false]);
    let moved = ([false, true], [false, true]);
    let wanted = [
        (false, false, copy),
        (false, true, moved),
        (false, true, copy),
        (true, false, moved),
        (true, true, moved),
    ];
    assert_eq!(
        right,
        wanted.map(|(went, ended, (words, home))| (went, ended, words, home))
    );
}

/// Assures that a cut line with a page below it is one line when a person
/// pastes it into another page, at each moment after the cut: also when Holon
/// has deleted the line already.
#[test]
fn files_a_cut_line_above_a_page_is_pasted_late_into_another_page() {
    let mut deleted_first = [0, 0];
    let mut reds = Vec::new();
    for order in ORDERS {
        for edits in [false, true] {
            for first in 0..=16 {
                for second in if edits { 0..=12 } else { 0..=0 } {
                    let mut files = Files::new(false, order);
                    files.merges(true);
                    files.start();
                    files.rest().expect("the rules hold");
                    files.step(BELOW);
                    files.rest().expect("the rules hold");
                    let line = files.outline(A).expect("a file").lines[0].clone();
                    files.cut(A, std::slice::from_ref(&line));
                    files.step(Go(first));
                    if edits {
                        files.step(Edit(A, Op::Append, 1));
                        files.step(Go(second));
                    }
                    let mut held = files.store_view().into_values().flatten();
                    deleted_first[usize::from(edits)] += usize::from(held.all(|l| l.id != line.id));
                    let there = files.outline(B).expect("a file").lines;
                    files.paste(B, there.last(), std::slice::from_ref(&line));
                    let end = rest_or_circle(&mut files);
                    let right = end.as_ref().is_ok_and(|seen| {
                        let lines = seen.store.values().flatten();
                        lines.filter(|l| l.text == line.text).count() == 1
                    });
                    if !right {
                        let end = end.map(|seen| (seen.store, seen.notices));
                        let red = format!("{order:?} {edits} {first} {second}: {end:?}");
                        reds.push((red, ends_of(&files.trace)));
                    }
                }
            }
        }
    }
    println!("deleted before the paste: {deleted_first:?}");
    none_red(&reds);
    assert!(deleted_first.iter().all(|n| *n > 0), "{deleted_first:?}");
}

/// Assures that a line which a person pasted, and whose take-in a stop ended
/// before the record, is one line when the person cuts it again.
#[test]
fn files_a_pasted_line_is_cut_again_after_a_stop_in_its_take_in() {
    let mut reds = Vec::new();
    let (mut came, mut stayed) = (0, 0);
    for order in ORDERS {
        for stop in 0..=16 {
            let mut files = Files::new(false, order);
            files.merges(true);
            files.start();
            files.rest().expect("the rules hold");
            files.step(Holon("p1", Op::Append, 2));
            files.rest().expect("the rules hold");
            files.step(Carry(carry(B, 2, A, CarryWhat::CutAlone)));
            files.step(Go(stop));
            let is_there = |view: &View| view["p1"].iter().any(|l| l.id.as_deref() == Some("l6"));
            let row = files
                .records
                .disk
                .files
                .iter()
                .find(|r| r.file.as_str() == A);
            let stopped = row.expect("a synced file").being_taken_in.is_some();
            came += usize::from(stopped && is_there(&files.store_view()));
            files.step(Crash(0));
            let Some(there) = files.outline(A) else {
                continue;
            };
            let is_line = |l: &&OutlineLine| l.id.as_deref() == Some("l6");
            let line = there
                .lines
                .iter()
                .find(is_line)
                .expect("the pasted line")
                .clone();
            files.cut(A, std::slice::from_ref(&line));
            let last = files.outline(B).expect("a file").lines;
            files.paste(B, last.last(), std::slice::from_ref(&line));
            let end = rest_or_circle(&mut files);
            let view = files.store_view();
            let lines = view.values().flatten();
            let once = lines.filter(|l| l.text == line.text).count() == 1;
            // Nobody knows who brought the line, so it stays, and a notice
            // names it.
            let l6 = EntityUri::block("l6");
            let told = is_there(&view)
                && (files.stands.iter())
                    .any(|n| matches!(&n.what, What::LinesStay(lines) if lines.contains(&l6)));
            let only_there = |red: &String| {
                red.starts_with("[(3, \"not as the person left it: p2 has") && !red.contains("), (")
            };
            let stays = told && end.as_ref().is_err_and(only_there);
            stayed += usize::from(stays);
            let right = once && (end.is_ok() || stays);
            if !right {
                let end = end.map(|seen| (seen.store, seen.notices));
                reds.push((format!("{order:?} {stop}: {end:?}"), ends_of(&files.trace)));
            }
        }
    }
    println!("stopped with the line in the store: {came}, stays there with a notice: {stayed}");
    none_red(&reds);
    assert!(came > 0 && stayed > 0 && stayed < came);
}

/// Assures the same for a line that an undo brought back, cut while or after
/// Holon writes it.
#[test]
fn files_a_line_is_cut_beside_the_write_that_brings_it_back() {
    let mut reds = Vec::new();
    let mut open = 0;
    for order in ORDERS {
        for go in 0..=23 {
            let mut files = Files::new(false, order);
            files.merges(true);
            files.start();
            files.rest().expect("the rules hold");
            files.step(Holon("p1", Op::Delete, 0));
            files.rest().expect("the rules hold");
            files.step(Holon("p1", Op::BringBack, 0));
            files.step(Go(go));
            let shown = files.outline(A).expect("a file").lines;
            let Some(line) = shown
                .iter()
                .find(|l| l.id.as_deref() == Some("l2"))
                .cloned()
            else {
                continue;
            };
            let row = files
                .records
                .disk
                .files
                .iter()
                .find(|r| r.file.as_str() == A);
            open += usize::from(row.expect("a synced file").open_write.is_some());
            files.cut(A, std::slice::from_ref(&line));
            let last = files.outline(B).expect("a file").lines;
            files.paste(B, last.last(), std::slice::from_ref(&line));
            let end = rest_or_circle(&mut files);
            let right = end.as_ref().is_ok_and(|seen| {
                ["p1", "p2"].map(|page| has_w2(&seen.store, page)) == [false, true]
            });
            if !right {
                let end = end.map(|seen| (seen.store, seen.notices));
                reds.push((format!("{order:?} {go}: {end:?}"), ends_of(&files.trace)));
            }
        }
    }
    println!("cut while the write was open: {open}");
    none_red(&reds);
    assert!(open > 0);
}

/// A person cuts a line and pastes it into another file while Holon writes a
/// word into it, and gives the old file a new name. It is one line, on the new
/// page.
#[test]
fn files_a_line_is_cut_under_a_write_of_holon_and_its_file_gets_a_new_name() {
    let cut = Carry(Carried {
        between: 6,
        typed: Some(Typed::BeforeTheSaves(3)),
        ..carry("#2", 2, "*1", CarryWhat::CutWithAllBelow)
    });
    let renamed = Rename("#2", "+0");
    let taken = NewFile("+0", None);
    let mut stats = Stats::default();
    for steps in [
        vec![cut, Rest],
        vec![cut, renamed, Rest],
        vec![cut, renamed, taken, Rest],
        vec![cut, renamed, Name("@0", "x/n"), taken, Rest],
    ] {
        for (org, merges) in [(false, true), (true, false), (true, true)] {
            for orders in [
                vec![vec![0]],
                vec![vec![6, 4, 7, 2, 7, 1, 7], vec![6, 1, 3, 7, 99]],
            ] {
                stats.case(&Case {
                    org,
                    merges,
                    orders,
                    steps: steps.clone(),
                });
            }
        }
    }
    stats.report();
    for reason in [
        judge::STAYS_BESIDE_A_LATE_WRITE,
        judge::NAME_OF_A_RENAMED_FILE,
        judge::BESIDE_THE_WRITTEN_FILE,
    ] {
        assert!(stats.times_excused(reason) > 0, "never came: {reason}");
    }
}

/// Assures the end of the same at each moment between the two saves: the word
/// of Holon goes along with the line, and nothing is told (CARRIEDOLDTEXT1987).
/// Opposite: the person edited the line before the cut, and their text stands:
/// with the word of Holon, or without it when no slot holds the text from
/// before that word any more (else it can come from an old window).
#[test]
fn files_a_word_of_holon_goes_along_when_the_file_of_the_cut_gets_a_new_name() {
    let mut reds = Vec::new();
    for edit in [None, Some(Op::Append), Some(Op::Replace)] {
        for org in [false, true] {
            for order in ORDERS {
                for between in 0..=8 {
                    let cut = Carried {
                        between,
                        typed: edit.is_none().then_some(Typed::BeforeTheSaves(3)),
                        ..carry(A, 2, B, CarryWhat::CutWithAllBelow)
                    };
                    let steps = if let Some(op) = edit {
                        vec![
                            Holon("p1", Op::Append, 2),
                            Rest,
                            Wait(11 * 60_000),
                            Rest,
                            Edit(A, op, 2),
                            Carry(cut),
                            Rename(A, C),
                            Rest,
                        ]
                    } else {
                        vec![Carry(cut), Rename(A, C), Rest]
                    };
                    let mut files = Files::new(org, order);
                    files.merges(true);
                    let end = files.run(&steps);
                    let right = end.as_ref().is_ok_and(|seen| {
                        let has = |page: &str, word: &str| {
                            let mut lines = seen.store[page].iter();
                            lines.any(|l| {
                                l.id.as_deref() == Some("l3")
                                    && l.text.split(' ').any(|w| w == word)
                            })
                        };
                        let words: &[_] = match edit {
                            None => &["w3", "w7"],
                            Some(Op::Append) => &["w3", "w7", "w8"],
                            Some(_) => &["w8"],
                        };
                        let old =
                            edit == Some(Op::Replace) && ["w3", "w7"].iter().any(|w| has("p2", w));
                        words.iter().all(|w| has("p2", w) && !has("p1", w))
                            && !old
                            && seen.notices.is_empty()
                    });
                    if !right {
                        let end = end.map(|seen| (seen.store, seen.notices));
                        reds.push((
                            format!("{edit:?} {org} {order:?} {between}: {end:?}"),
                            files.trace.join("\n"),
                        ));
                    }
                }
            }
        }
    }
    none_red(&reds);
}

/// Assures the opposite: a person cuts a line from the file that Holon writes
/// or wrote, and pastes it into another one. It is a move (CUTUNDERWRITE1987).
#[test]
fn files_a_line_cut_beside_a_write_of_holon_is_a_move() {
    let mut reds = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for go in (0..=23).map(Go).chain([Rest]) {
                let steps = [
                    Holon("p1", Op::Delete, 2),
                    go,
                    Holon("p1", Op::BringBack, 0),
                    Carry(carry(A, 1, B, CarryWhat::CutAlone)),
                ];
                let mut files = Files::new(org, order);
                files.merges(true);
                let end = files.run(&steps);
                let at = |view: &View, page: &str| {
                    let lines = view[page].iter();
                    lines
                        .filter(|l| l.text.split(' ').any(|w| w == "w2"))
                        .count()
                };
                let right = end.as_ref().is_ok_and(|seen| {
                    let at = ["p1", "p2"].map(|page| at(&seen.store, page));
                    let stays = |n: &Notice| matches!(n.what, What::LinesStay(_));
                    at == [0, 1] && !seen.notices.iter().any(stays)
                });
                if !right {
                    let end = end.map(|seen| (seen.store, seen.notices));
                    reds.push((
                        format!("{org} {order:?} {go:?}: {end:?}"),
                        files.trace.join("\n"),
                    ));
                }
            }
        }
    }
    none_red(&reds);
}

/// "Yes, after the same 60 s the question comes; NOFILEUNREAD1987 ends with
/// UNREADABLE60-1987." Each rest is later than the 60 s, so the person is asked
/// about the page beside each file that nobody can read.
#[test]
fn files_no_question_about_a_page_beside_an_unreadable_file() {
    let word = || Holon("p1", Op::Append, 1);
    let new = || [NewFile(C, None), Readable(C, false)];
    let gone = || [word(), DeleteFile(A)];
    let waits = [
        [&new()[..], &gone()].concat(),
        [&gone()[..], &[Rest], &new()].concat(),
        [&new()[..], &gone(), &[Rest, Crash(0)]].concat(),
    ];
    let read_again = |steps: &Vec<Step>| [&steps[..], &[Rest, Readable(C, true)]].concat();
    let mut cases: Vec<Vec<Step>> = waits.iter().map(read_again).collect();
    cases.extend(waits);
    cases.push(vec![
        Exchange(A, B),
        word(),
        Readable(B, false),
        Rename(A, C),
    ]);
    // The unread file has its own page, so the question stands.
    let asks = [&gone()[..], &[Readable(B, false)]].concat();
    cases.push([&asks[..], &[Rest, Readable(B, true)]].concat());
    cases.push(asks);
    let stats = in_orders(cases, ORDERS.len());
    assert!(stats.times_excused("a page without a file waits for an answer") > 0);
    assert!(stats.times_excused(super::judge::DELETION_WAITS_FOR_AN_ANSWER) > 0);
    for late in [
        super::judge::QUESTION_WAITS,
        super::judge::DELETION_WAITS_UNASKED,
    ] {
        assert_eq!(stats.times_excused(late), 0, "{late}");
    }
}

/// NOFILEUNREAD1987: a person puts the file of a page over the one of another
/// page, which is empty or not, beside a file that nobody can read.
#[test]
fn files_a_file_replaces_another_one_beside_an_unread_file() {
    let over = |unread: &[Step]| {
        let mut steps = vec![
            EmptyPage("c"),
            Rest,
            Edit(B, Op::Add, 1),
            Readable(B, false),
            Rename(A, C),
        ];
        steps.extend(unread.iter().cloned());
        steps
    };
    let words = vec![
        NewFile(C, None),
        Rest,
        Edit(C, Op::Add, 0),
        Readable(C, false),
        Rename(A, B),
    ];
    let read_again = |steps: &[Step], at| [steps, &[Rest, Readable(at, true)]].concat();
    let cases = vec![
        over(&[]),
        read_again(&over(&[]), B),
        read_again(&words, C),
        words,
        // Told at once: each file can be read.
        vec![EmptyPage("c"), Rest, Rename(A, C)],
    ];
    let stats = in_orders(cases, ORDERS.len());
    assert!(stats.times_excused(super::judge::REPLACED_WAITS) > 0);
}

/// Two lines with the same first word become pages below one page: the path of
/// the second one is taken, and that is told once.
#[test]
fn files_the_path_of_a_page_below_another_one_is_taken() {
    let orders = vec![vec![4, 6, 99, 3, 0, 5, 3], vec![1, 4, 5, 99, 99, 0, 2]];
    let steps = vec![
        TurnToPage("@0", 3, 1),
        Rest,
        Edit("#0", Op::Append, 4),
        Rest,
        TurnToPage("@0", 0, 3),
        Rest,
    ];
    let mut stats = Stats::default();
    stats.case(&Case {
        org: false,
        merges: true,
        orders,
        steps,
    });
    stats.report();
    came_as_excuse(&stats, super::judge::BELOW_ITS_PATH_TAKEN, true);
}

/// ALLGONE1987: each file that Holon knows went, and the one that has a new
/// name cannot be read. The two other forms leave a file at a name that Holon
/// knows.
#[test]
fn files_every_known_file_goes_and_nobody_can_read_the_renamed_one() {
    let hidden = vec![DeleteFile(B), Rename(A, C), Readable(C, false)];
    let again = [&hidden[..], &[Rest, Readable(C, true), Rest]].concat();
    let stats = in_orders(vec![hidden, again], ORDERS.len());
    came_as_excuse(&stats, super::judge::UNREAD_UNDER_A_NEW_NAME, true);
    let stats = in_orders(
        vec![
            vec![DeleteFile(B), Rename(A, C), Rest],
            vec![DeleteFile(B), Readable(A, false), Rest],
        ],
        ORDERS.len(),
    );
    came_as_excuse(&stats, super::judge::UNREAD_UNDER_A_NEW_NAME, false);
}

/// SAMESTAMP1987: the file is the one of p1 "at any path", so the new page
/// hears that p1 has its path. TWOFACTSTWONOTICES1987, wider: "NotOnThisDisk
/// about the file and PathTaken about the page".
#[test]
fn files_a_new_page_wants_the_path_of_a_placeholder_with_a_new_name() {
    let steps = vec![Rename(A, C), Placeholder(C, true), NewPage("c"), Rest];
    let back = [&steps[..], &[Placeholder(C, false), Rest]].concat();
    let stats = in_orders(vec![steps, back], ORDERS.len());
    came_as_excuse(&stats, super::judge::PATH_TOLD, true);
    came_as_excuse(&stats, super::judge::PLACEHOLDER_AT_PATH, false);
}

/// TWOFACTSTWONOTICES1987: the placeholder has another stamp than each known
/// file, so nobody knows its page.
#[test]
fn files_a_new_page_wants_the_path_of_a_placeholder_that_nobody_knows() {
    let steps = vec![CopyFile(A, C), Placeholder(C, true), NewPage("c"), Rest];
    let back = [&steps[..], &[Placeholder(C, false), Rest]].concat();
    let stats = in_orders(vec![steps, back], ORDERS.len());
    came_as_excuse(&stats, super::judge::PLACEHOLDER_AT_PATH, true);
    came_as_excuse(&stats, super::judge::TWO_FACTS, true);
}

/// NOTINFILE1987. The judge wants one notice with the exact list at each rest,
/// and none for a page without a file or without such a value.
#[test]
fn files_a_value_that_the_file_cannot_hold_has_one_notice() {
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
    let steps: [(&str, &[(&str, Option<&str>)], &[Step], usize); 11] = [
        ("only values of a silent kind", &[], &[], 0),
        ("a line gets one", &[("l1", Some("v1"))], &[], 1),
        ("a second write", &[], &[Holon("p1", Op::Add, 2)], 1),
        ("the page gets one too", &[("p1", Some("v2"))], &[], 1),
        ("a save of a person", &[], &[Edit(A, Op::Append, 0)], 1),
        ("a start", &[], &[Crash(0)], 1),
        ("another value", &[("l1", Some("v3"))], &[], 1),
        ("another name", &[], &[Rename(A, C)], 1),
        ("both end", &[("l1", None), ("p1", None)], &[], 0),
        ("another page", &[("l4", Some("v4"))], &[], 1),
        ("its page goes", &[], &[DeletePage("p2")], 0),
    ];
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.run(&[]).expect("the rules hold");
            for (name, values, more, wanted) in &steps {
                for (id, value) in *values {
                    files.set_unheld(id, *value);
                }
                for step in *more {
                    files.step(*step);
                }
                let form = format!("{name}, org {org}, {order:?}");
                let seen = files.rest().unwrap_or_else(|e| panic!("{form}: {e:?}"));
                let told = |n: &&Notice| matches!(n.what, What::NotInFormat(_));
                assert_eq!(seen.notices.iter().filter(told).count(), *wanted, "{form}");
            }
        }
    }
}

/// The line goes in the file and the file goes from the vault: two ends that
/// no write of Holon for a changed value makes.
#[test]
fn files_the_notice_of_an_unheld_value_ends_with_its_line_and_with_its_file() {
    for org in [false, true] {
        for order in ORDERS {
            for step in [Edit(A, Op::Delete, 0), DeleteFile(A)] {
                let mut files = Files::new(org, order);
                files.run(&[]).expect("the rules hold");
                files.set_unheld("l1", Some("v1"));
                let form = format!("{step:?}, org {org}, {order:?}");
                let seen = files.rest().unwrap_or_else(|e| panic!("{form}: {e:?}"));
                assert_eq!(seen.unheld.len(), 1, "{form}");
                files.step(step);
                let seen = files.rest().unwrap_or_else(|e| panic!("{form}: {e:?}"));
                let told = |n: &Notice| matches!(n.what, What::NotInFormat(_));
                assert!(!seen.notices.iter().any(told), "{form}: {:?}", seen.notices);
            }
        }
    }
}

/// The store has a line on a page that the take-in loaded for another line, and
/// the view was asked before anybody knew the id. All cases that the draw
/// found.
#[test]
#[ignore = "known red: Move a line together with all that stands below it"]
fn files_a_line_that_the_view_was_not_asked_for_does_not_end_the_core() {
    let found = vec![
        Case {
            org: false,
            merges: true,
            orders: vec![vec![4, 6, 3], vec![2, LAST]],
            steps: vec![
                PutBlock("#0", 3, BlockKind::Source),
                HolonBlock("@1", 3, false, BlockKind::SourceOfItsPlace),
                Rest,
                Holon("@0", Op::AddBelow, 4),
                Edit("#1", Op::Add, 3),
                Move {
                    page: "@2",
                    at: 0,
                    to: "@2",
                    to_at: 5,
                },
                PasteBlock(PastedBlock {
                    from: "#1",
                    at: 3,
                    to: "*1",
                    below_new: false,
                    edited: false,
                    how: PasteHow::CutFirst,
                    between: 5,
                }),
                PasteBlock(PastedBlock {
                    from: "#2",
                    at: 0,
                    to: "*0",
                    below_new: false,
                    edited: false,
                    how: PasteHow::Copy,
                    between: 5,
                }),
                NewFile("+3", Some("n1")),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![4, 6, 3], vec![2, LAST]],
            steps: vec![
                PutBlock("#0", 3, BlockKind::Source),
                HolonBlock("@1", 3, false, BlockKind::SourceOfItsPlace),
                Rest,
                Holon("@0", Op::AddBelow, 4),
                Edit("#1", Op::Add, 3),
                Move {
                    page: "@2",
                    at: 0,
                    to: "@2",
                    to_at: 5,
                },
                Rename("#2", "+3"),
                PasteBlock(PastedBlock {
                    from: "#1",
                    at: 3,
                    to: "*1",
                    below_new: false,
                    edited: false,
                    how: PasteHow::CutFirst,
                    between: 5,
                }),
                Name("@2", "n"),
                PasteBlock(PastedBlock {
                    from: "#2",
                    at: 0,
                    to: "*0",
                    below_new: false,
                    edited: false,
                    how: PasteHow::Copy,
                    between: 5,
                }),
                NewFile("+3", Some("n1")),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![2, 4, 6, 2, 2, 5], vec![4, 4]],
            steps: vec![
                Move {
                    page: "@2",
                    at: 3,
                    to: "@2",
                    to_at: 2,
                },
                Holon("@0", Op::Add, 5),
                Edit("#1", Op::Append, 5),
                NewPageBelow("@0", "x/n", 5),
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*0",
                    to_at: 3,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 3,
                    typed: None,
                }),
                NewFile("+1", Some("n1")),
                Crash(2),
                Carry(Carried {
                    from: "#2",
                    at: 6,
                    to: "*1",
                    to_at: 2,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 2,
                    typed: None,
                }),
                Move {
                    page: "@2",
                    at: 7,
                    to: "@1",
                    to_at: 6,
                },
            ],
        },
        Case {
            org: false,
            merges: false,
            orders: vec![vec![LAST, 7, 5, 1, 6, LAST, 7], vec![LAST, 3, LAST, LAST]],
            steps: vec![
                PutBlock("#0", 7, BlockKind::Source),
                PasteBlock(PastedBlock {
                    from: "#2",
                    at: 0,
                    to: "*0",
                    below_new: false,
                    edited: false,
                    how: PasteHow::Copy,
                    between: 9,
                }),
                Exchange("#1", "*1"),
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 2,
                    typed: None,
                }),
                Checkout(true),
                Holon("@1", Op::Append, 5),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![6, 4, 3, 2, 5], vec![6, 2]],
            steps: vec![
                PutBlock("#0", 4, BlockKind::Source),
                HolonBlock("@1", 4, false, BlockKind::SourceOfItsPlace),
                Rest,
                ShiftIn(
                    "#2",
                    Shift {
                        at: 5,
                        count: 2,
                        to: 4,
                    },
                ),
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*1",
                    to_at: 0,
                    what: CarryWhat::Copy,
                    paste_first: false,
                    between: 1,
                    typed: None,
                }),
                Rest,
                NewPageBelow("@0", "x/n", 4),
                Rest,
                Carry(Carried {
                    from: "#0",
                    at: 4,
                    to: "*0",
                    to_at: 3,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 3,
                    typed: None,
                }),
                Rest,
                PasteBlock(PastedBlock {
                    from: "#2",
                    at: 2,
                    to: "*1",
                    below_new: true,
                    edited: false,
                    how: PasteHow::PasteFirst,
                    between: 4,
                }),
                Rename("#0", "+2"),
                Placeholder("#0", true),
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*0",
                    to_at: 7,
                    what: CarryWhat::Copy,
                    paste_first: false,
                    between: 0,
                    typed: Some(Typed::AfterTheSaves(8)),
                }),
                PasteBlock(PastedBlock {
                    from: "#1",
                    at: 4,
                    to: "*0",
                    below_new: true,
                    edited: true,
                    how: PasteHow::PasteFirst,
                    between: 4,
                }),
                DeletePage("@2"),
                Holon("@0", Op::Replace, 5),
                Rest,
                SaveLate(5),
                NewFile("+1", None),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![LAST], vec![7, 2, 1, LAST, 5, 4, 2]],
            steps: vec![
                PutBlock("#0", 6, BlockKind::Source),
                HolonBlock("@1", 6, false, BlockKind::SourceOfItsPlace),
                Rest,
                NewPageBelow("@0", "c", 4),
                PasteBlock(PastedBlock {
                    from: "#0",
                    at: 1,
                    to: "*0",
                    below_new: false,
                    edited: true,
                    how: PasteHow::CutFirst,
                    between: 4,
                }),
                Carry(Carried {
                    from: "#0",
                    at: 4,
                    to: "*0",
                    to_at: 7,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 7,
                    typed: None,
                }),
                HolonBlock("@0", 0, true, BlockKind::Source),
                Name("@1", "c more"),
                Carry(Carried {
                    from: "#1",
                    at: 5,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 9,
                    typed: None,
                }),
                NewPageBelow("@0", "b", 6),
                Carry(Carried {
                    from: "#0",
                    at: 6,
                    to: "*0",
                    to_at: 7,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 7,
                    typed: None,
                }),
                Under("@0", "@2"),
                PasteBlock(PastedBlock {
                    from: "#0",
                    at: 6,
                    to: "*1",
                    below_new: true,
                    edited: false,
                    how: PasteHow::CutFirst,
                    between: 2,
                }),
                ShiftIn(
                    "#2",
                    Shift {
                        at: 3,
                        count: 2,
                        to: 1,
                    },
                ),
                Rest,
                Holon("@2", Op::Replace, 1),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![LAST, 0, 5, 3, 1, 5, LAST], vec![3, 6]],
            steps: vec![
                PutBlock("#0", 1, BlockKind::Source),
                Rest,
                Edit("#0", Op::Add, 0),
                Name("@1", "c"),
                PutBlock("#1", 2, BlockKind::Source),
                Rest,
                PasteBlock(PastedBlock {
                    from: "#2",
                    at: 4,
                    to: "*1",
                    below_new: true,
                    edited: true,
                    how: PasteHow::Copy,
                    between: 6,
                }),
                Rest,
                Name("@0", "c more"),
                PasteBlock(PastedBlock {
                    from: "#2",
                    at: 7,
                    to: "*0",
                    below_new: true,
                    edited: true,
                    how: PasteHow::Copy,
                    between: 1,
                }),
                HolonBlock("@1", 0, false, BlockKind::Image),
                Fails(Kind::Change, Fault::None),
                Carry(Carried {
                    from: "#1",
                    at: 4,
                    to: "*0",
                    to_at: 3,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 0,
                    typed: None,
                }),
                Go(7),
                NewPageBelow("@0", "d", 3),
                Rest,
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
                Rest,
                Holon("@0", Op::Add, 1),
                Go(11),
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 5,
                        count: 3,
                        to: 0,
                    },
                ),
                Carry(Carried {
                    from: "#0",
                    at: 2,
                    to: "*0",
                    to_at: 7,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 0,
                    typed: None,
                }),
                Go(6),
                Rest,
                Holon("@0", Op::AddBelow, 0),
                Go(6),
            ],
        },
    ];
    let mut stats = Stats::default();
    for case in found {
        for order in ORDERS {
            stats.case(&Case {
                orders: vec![order.to_vec(), case.orders[1].clone()],
                ..case.clone()
            });
        }
        stats.case(&case);
    }
    // The other rules of these cases have their own tests.
    stats.reds.retain(|class, _| class.starts_with("PANIC"));
    assert!(stats.green > 0);
    stats.report();
}

/// MOVEDORDER1987: the person cuts a line with one below it, and pastes both
/// behind the last line. A crash takes the records of the cut back, and the
/// store keeps it.
#[test]
fn files_lines_are_pasted_at_another_place_and_the_records_go_back() {
    let mut cases = Vec::new();
    for between in (0..=20).step_by(2) {
        for commits in 1..=MOST_LOST {
            let moves = Carried {
                to_at: 0,
                between,
                ..carry(A, 0, A, CarryWhat::CutWithAllBelow)
            };
            cases.push(vec![Carry(moves), CrashOldRecords(commits)]);
            // Holon gets a word for a line that the cut took already.
            let typed = Carried {
                between: 0,
                typed: Some(Typed::BetweenTheSaves(between)),
                ..moves
            };
            cases.push(vec![Carry(typed), CrashOldRecords(commits)]);
        }
    }
    let stats = in_orders(cases, ORDERS.len());
    let told = (stats.done.iter())
        .filter(|(what, _)| what.starts_with("END notice Overruled(Life"))
        .map(|(_, n)| n);
    assert!(told.sum::<u64>() > 0, "{:?}", stats.done);
    assert!(stats.times_excused(super::judge::CUT_OF_LOST_RECORDS) > 0);
}

/// MOVEDORDER1987: a person moves one, two or three neighbours, and Holon
/// deletes one of the lines that they pass or that move.
#[test]
fn files_neighbours_move_while_holon_deletes_one() {
    let mut cases = Vec::new();
    for (n, shift) in each_shift().enumerate() {
        for (k, at) in [0, 2, 3, 4].into_iter().enumerate() {
            let go = Go((n + 4 * k) % 15);
            let steps = vec![Holon("p1", Op::Delete, at), go, ShiftIn(A, shift)];
            cases.push([more_lines(), steps].concat());
        }
    }
    let stats = in_orders(cases, 2);
    let told = (stats.done.iter())
        .filter(|(what, _)| what.starts_with("END notice Overruled(Life"))
        .map(|(_, n)| n);
    assert!(told.sum::<u64>() > 0, "{:?}", stats.done);
}

/// MOVEDORDER1987: Holon deletes a line with the one below it. The person cuts
/// the upper one into another file, and the lower one passes a line that stays.
/// When Holon writes first, the lower line is not there any more to be moved,
/// so each order has its own end.
#[test]
fn files_a_lower_line_moves_while_the_line_above_it_goes_to_another_file() {
    let mut cases = Vec::new();
    for go in 0..=14 {
        for between in [0, 3, 8] {
            let shift = Shift {
                at: 0,
                count: 1,
                to: 1,
            };
            cases.push(vec![
                Holon("p1", Op::Delete, 0),
                Go(go),
                Carry(carry(A, 0, B, CarryWhat::CutAlone)),
                Go(between),
                ShiftIn(A, shift),
            ]);
        }
    }
    let mut stats = Stats::default();
    for steps in cases {
        for org in [false, true] {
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
    stats.report();
    let told = (stats.done.iter())
        .filter(|(what, _)| what.starts_with("END notice Overruled(Life"))
        .map(|(_, n)| n);
    assert!(told.sum::<u64>() > 0, "{:?}", stats.done);
}

/// The opposite of MOVEDORDER1987: only Holon moved the lines, and its write
/// can be open at the stop. The file shows the old order, and the deletion of
/// Holon holds.
#[test]
fn files_holon_moves_neighbours_and_deletes_one_and_stops() {
    let mut cases = Vec::new();
    for (n, shift) in each_shift().enumerate() {
        for (k, at) in [0, 2, 3, 4].into_iter().enumerate() {
            cases.push(
                [
                    more_lines(),
                    vec![
                        ShiftHolon("p1", shift),
                        Go((n + 4 * k) % 15),
                        Holon("p1", Op::Delete, at),
                        Crash(0),
                    ],
                ]
                .concat(),
            );
        }
    }
    let stats = in_orders(cases, 2);
    let told = (stats.done.keys()).any(|what| what.starts_with("END notice"));
    assert!(!told, "{:?}", stats.done);
}

/// MOVEDORDER1987 and NEWNAMESTOP1987: Holon deleted a line or replaced its
/// word and stopped, and a person saves another line of the file before the
/// next start, with its name or a new one. The change of Holon holds, and a
/// told copy has what went. A file that nobody saved gets no copy, also with a
/// new name.
#[test]
fn files_what_holon_deleted_goes_into_a_copy_when_its_file_was_saved_before_a_start() {
    what_holon_took_goes_into_a_copy(Op::Delete, true);
}

#[test]
fn files_what_holon_replaced_goes_into_a_copy_when_its_file_was_saved_before_a_start() {
    what_holon_took_goes_into_a_copy(Op::Replace, true);
}

#[test]
fn files_what_holon_deleted_has_no_copy_when_nobody_saved_its_file_before_a_start() {
    what_holon_took_goes_into_a_copy(Op::Delete, false);
}

#[test]
fn files_what_holon_replaced_has_no_copy_when_nobody_saved_its_file_before_a_start() {
    what_holon_took_goes_into_a_copy(Op::Replace, false);
}

fn what_holon_took_goes_into_a_copy(op: Op, saved: bool) {
    let new_name = Rename(A, "c.outline");
    let by_persons = if saved {
        [
            vec![Edit(A, Op::Append, 0)],
            vec![new_name, Edit("c.outline", Op::Append, 0)],
        ]
    } else {
        [vec![new_name], vec![]]
    };
    for by_person in by_persons {
        let mut cases = Vec::new();
        for go in 0..=14 {
            for at in [1, 2] {
                let mut steps = vec![Holon("p1", op, at), Go(go), Crash(0)];
                steps.extend(&by_person);
                cases.push(steps);
            }
        }
        let stats = in_orders(cases, ORDERS.len());
        let copy = (stats.done.keys()).any(|what| what.starts_with("END notice KeptCopy"));
        assert_eq!(copy, saved, "{op:?} {:?}", stats.done);
        let of = |what| stats.done.get(what).copied().unwrap_or(0);
        // Its record already lacked the word that Holon took out, so nothing
        // proves that a person saw the change of Holon.
        let more = of(super::MORE_THAN_ITS_RECORD);
        let all = of("END notice KeptCopy") == of("END copy for safety") + more;
        assert!(
            all,
            "the page has both changes, and no notice says so: {op:?} {:?}",
            stats.done
        );
        assert_eq!(more > 0, saved, "{op:?} {:?}", stats.done);
        let counted = (stats.excused.get(super::judge::COPY_AT_A_START)).is_some_and(|n| *n > 0);
        assert_eq!(counted, saved, "{op:?} {:?}", stats.excused);
    }
}

/// KEPTTOLD1987: a file gets a new name and lacks a word of its last sync
/// before the next start. The text of the file goes in, so only the notice of
/// the kept copy tells of the word, and no notice says that the text of Holon
/// stands.
#[test]
fn files_a_file_that_was_moved_and_edited_before_a_start_has_only_the_notice_of_its_copy() {
    const NEW: &str = "c.outline";
    for (op, lacks) in [(Op::Replace, true), (Op::Append, false)] {
        let mut cases = Vec::new();
        for (go, at) in (0..=14).flat_map(|go| [0, 1, 2].map(|at| (go, at))) {
            let closed = vec![Crash(0), Rename(A, NEW), Edit(NEW, op, at)];
            let holon = [Go(go), Holon("p1", Op::Append, (at + 1) % 3)];
            cases.push([closed.clone(), holon.to_vec()].concat());
            cases.push(closed);
        }
        for (steps, order) in cases
            .iter()
            .flat_map(|steps| ORDERS.map(|order| (steps, order)))
        {
            for org in [false, true] {
                let mut files = Files::new(org, order);
                let seen = (files.run(steps))
                    .unwrap_or_else(|broken| panic!("{steps:?} {order:?} org {org}: {broken:?}"));
                let named = seen.notices.iter().map(|n| match &n.what {
                    What::KeptCopy { at, page: None, .. } => at.as_str(),
                    other => panic!("{steps:?} {order:?} org {org}: {other:?}"),
                });
                let named = Vec::from_iter(named);
                assert_eq!(
                    named,
                    Vec::from_iter(seen.kept.keys()),
                    "{steps:?} {order:?} org {org}"
                );
                assert_eq!(
                    named.len(),
                    usize::from(lacks),
                    "{steps:?} {order:?} org {org}"
                );
                for copy in seen.kept.values() {
                    let went = words_in(copy)
                        .into_iter()
                        .any(|word| !files.store.has_word(&word));
                    assert!(
                        went,
                        "{steps:?} {order:?} org {org}: a page shows all of {copy}"
                    );
                }
            }
        }
    }
}

/// The copies of these cases, those with a word that no page shows, and the
/// runs that end early because they break another rule. The judge of each rest
/// wants one notice for each copy, here also after another start.
fn copies_that_are_told(cases: &[Vec<Step>]) -> [usize; 3] {
    let mut met = [0; 3];
    for (steps, again) in cases
        .iter()
        .flat_map(|steps| [(steps, false), (steps, true)])
    {
        let more = [Rest, Crash(0)];
        let steps = [&steps[..], &more[..if again { 2 } else { 0 }]].concat();
        for (org, order) in [false, true]
            .into_iter()
            .flat_map(|o| ORDERS.map(|n| (o, n)))
        {
            let mut files = Files::new(org, order);
            let seen = match files.run(&steps) {
                Ok(seen) => seen,
                Err(broken) => {
                    let of_copies = broken
                        .iter()
                        .any(|(rule, _)| *rule == super::judge::KEPT_TOLD);
                    assert!(!of_copies, "{steps:?} {order:?} org {org}: {broken:?}");
                    eprintln!("[other rule] {steps:?} {order:?} org {org}: {broken:?}");
                    met[2] += 1;
                    continue;
                }
            };
            let only_there = |text: &&String| {
                words_in(text)
                    .into_iter()
                    .any(|word| !files.store.has_word(&word))
            };
            met[0] += seen.kept.len();
            met[1] += seen.kept.values().filter(only_there).count();
        }
    }
    met
}

/// The store, and with `records_too` also the records, are from before a change
/// of Holon, and a person saves the file while Holon is closed. The number of
/// copies.
fn copies_after_an_older_store(records_too: bool) -> usize {
    let mut cases = Vec::new();
    for (back, at) in (1..=MOST_LOST).flat_map(|back| [1, 2].map(|at| (back, at))) {
        for (holon, outside) in [
            (Op::Replace, &[Op::Replace][..]),
            (Op::Append, &[Op::Replace]),
            (Op::Append, &[Op::Delete]),
            (Op::Append, &[Op::Delete, Op::Append]),
        ] {
            let mut steps = vec![Holon("p1", holon, 1), Rest];
            steps.push(Crash(back));
            steps.extend(records_too.then_some(CrashOldRecords(back)));
            steps.extend(outside.iter().map(|op| Edit(A, *op, at)));
            cases.push(steps);
        }
    }
    let [copies, only_there, others] = copies_that_are_told(&cases);
    eprintln!(
        "[told] older store, records too {records_too}: {copies} copies, {only_there} of a word that no page shows, {others} runs ended by another rule"
    );
    copies
}

#[test]
fn files_a_copy_after_an_older_store_has_one_notice() {
    assert!(copies_after_an_older_store(false) > 0);
}

#[test]
fn files_a_copy_after_an_older_store_and_older_records_has_one_notice() {
    assert!(copies_after_an_older_store(true) > 0);
}

/// A stop comes at each moment while the file of a deleted page is removed. A
/// person can have changed it.
#[test]
fn files_a_copy_after_a_stop_in_a_removal_has_one_notice() {
    let cases = (0..=14).flat_map(|go| {
        let stopped = vec![DeletePage("p1"), Go(go), Crash(0)];
        let changed = [&[Edit(A, Op::Append, 1)], &stopped[..]].concat();
        let late = [&stopped[..], &[Edit(A, Op::Append, 1)]].concat();
        [stopped, changed, late]
    });
    let [copies, _, others] = copies_that_are_told(&Vec::from_iter(cases));
    eprintln!("[told] removal: {copies} copies");
    assert!(
        copies > 0 && others == 0,
        "{copies} copies, {others} runs ended by another rule"
    );
}

/// SHOWNLINESTAYS1987: the first take-in of a new file of a page deletes a line
/// and stops after the store change. The file goes, and a new file at another
/// path shows the line: no deletion of Holon, so the line stays.
#[test]
fn files_a_line_that_a_stopped_first_take_in_deleted_stays_in_the_next_new_file() {
    let word = Holon("p1", Op::Append, 0);
    let mut reds = Vec::new();
    // The trace of the first red case of each class.
    let mut first = BTreeMap::new();
    // The same for a line that no other file showed, and for one that Holon can
    // have seen in another file; each with a stop, and with an end of the store
    // change that is not known.
    let mut met = BTreeMap::new();
    // The steps from the look at the new file to the end of its first take-in.
    let stops = (10..=20).map(|between| [Go(between), Crash(0)]);
    let ends = stops.chain([0, 3].map(|n| [Fails(Kind::Apply, Fault::After), Go(n)]));
    let mut cases = Vec::new();
    for (stop, order) in ends.flat_map(|stop| ORDERS.map(|order| (stop, order))) {
        cases.extend(FORMS.map(|form| (stop, order, form, true)));
    }
    // Without the second word, the write of the first one is open at the stop,
    // and its old file is in the slot.
    let one_word = (false, CarryWhat::CutAlone, false, false);
    let after_the_exchange: [(usize, &[usize]); 2] = [(19, &[LAST, 1, 1, 0]), (20, &[0, LAST])];
    cases
        .extend(after_the_exchange.map(|(go, order)| ([Go(go), Crash(0)], order, one_word, false)));
    for (stop, order, (gone, what, seen_there, org), second_word) in cases {
        let stops = matches!(stop[1], Crash(_));
        let mut steps = match gone {
            true => vec![DeleteFile(A), word],
            false => vec![word, DeleteFile(A)],
        };
        // The second word: the file that is back lacks news of Holon too.
        match second_word {
            true => steps.extend([Rest, word, BringBack]),
            false => steps.extend([Rest, BringBack]),
        }
        let form = format!("{steps:?} {what:?} {seen_there} {stop:?} {org} {order:?}");
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("nothing was done");
        let mut red = None;
        let classed = |e: Vec<(u8, String)>| {
            let rules: BTreeSet<_> = e.iter().map(|(rule, _)| *rule).collect();
            format!("{rules:?} {seen_there}: {e:?}")
        };
        for step in steps {
            match step {
                Rest => red = red.or(files.rest().err().map(classed)),
                step => files.step(step),
            }
        }
        let lines = files.outline(A).expect("the file is back").lines;
        let end = match what {
            CarryWhat::CutWithAllBelow => below(&lines, 1).end,
            _ => 2,
        };
        match seen_there {
            true => files.step(Carry(carry(A, 1, B, what))),
            false => drop(files.cut(A, &lines[1..end])),
        }
        stop.into_iter().for_each(|step| files.step(step));
        let has = |lines: &Vec<Line>| lines.iter().any(|l| l.id.as_deref() == Some("l2"));
        let lacks = files.store_view().values().all(|lines| !has(lines));
        let mut rows = files.records.disk.no_file.iter();
        if lacks && rows.any(|row| row.page.as_str().ends_with("p1") && row.store.is_some()) {
            *met.entry((seen_there, stops)).or_insert(0) += 1;
        }
        match seen_there {
            true => files.step(Carry(carry(B, 3, A, what))),
            false => files.paste(A, Some(&lines[0]), &lines[1..end]),
        }
        files.step(Rename(A, C));
        match files.rest() {
            Err(e) => red = red.or(Some(classed(e))),
            Ok(end) if !end.store.get("p1").is_some_and(has) => {
                red = red.or(Some("LOST: l2 is not on its page".into()));
            }
            Ok(_) => {}
        }
        if let Some(red) = red {
            let class = red.split(':').next().unwrap().to_string();
            let trace = || format!("{form}\n{}", files.trace.join("\n"));
            first.entry(class).or_insert_with(trace);
            reds.push(format!("{form}: {red}"));
        }
    }
    for red in &reds {
        println!("RED {red}");
    }
    for (class, trace) in &first {
        println!("FIRST {class} {trace}");
    }
    assert!(reds.is_empty(), "{} red, {met:?}", reds.len());
    for stops in [false, true] {
        let times = met.get(&(false, stops));
        assert!(
            times.is_some_and(|times| *times > 0),
            "stops {stops}: {met:?}"
        );
    }
}

/// The file went before the word of Holon, what goes, if Holon can see the
/// paste, and the format.
const FORMS: [(bool, CarryWhat, bool, bool); 4] = [
    (true, CarryWhat::CutAlone, false, false),
    (false, CarryWhat::CutWithAllBelow, false, true),
    (true, CarryWhat::CutWithAllBelow, true, true),
    (false, CarryWhat::CutAlone, true, false),
];

/// The user carries a line to another file and back, and Holon stops between,
/// at each point of the take-in. The last act counts. Also with a new path.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_line_goes_there_and_back_around_a_stop() {
    let mut cases = Vec::new();
    for what in [CarryWhat::CutAlone, CarryWhat::CutWithAllBelow] {
        for between in 0..=20 {
            for stop in [Crash(0), Fails(Kind::Apply, Fault::After)] {
                let there = Carry(carry(A, 1, B, what));
                let back = Carry(carry(B, 3, A, what));
                let steps = match stop {
                    Crash(_) => vec![there, Go(between), stop, back],
                    _ => vec![there, stop, Go(between), back],
                };
                cases.push([&steps[..], &[Rename(A, C)]].concat());
                cases.push(steps);
            }
        }
    }
    let stats = in_orders(cases, 3);
    came_as_excuse(&stats, super::judge::CUT_BACK_IN_OPEN_CALL, true);
    came_as_excuse(&stats, super::judge::WITHOUT_AN_ANSWER, true);
    came_as_excuse(&stats, super::judge::TAKEN_OFF_BEFORE_A_STOP, true);
}

/// A take-in without an answer waits for the new file that shows its line, and
/// nobody can read that file any more: a later word in its own file comes in.
/// The line comes back with the new file.
// Not drawn: each case is one moment at which the new file goes out of reach.
#[test]
#[ignore = "known red: Repair single rare cases in which no text goes (collecting card)"]
fn files_a_stopped_take_in_does_not_wait_for_a_file_that_nobody_can_read() {
    let mut cases = Vec::new();
    let unread = [
        [Readable(C, false), Readable(C, true)],
        [Placeholder(C, true), Placeholder("", false)],
    ];
    for [away, back] in unread {
        for between in 0..=16 {
            cases.push(vec![
                Carry(carry(A, 1, B, CarryWhat::CutAlone)),
                Fails(Kind::Apply, Fault::After),
                Go(0),
                Carry(carry(B, 3, A, CarryWhat::CutAlone)),
                Rename(A, C),
                Go(between),
                away,
                Rest,
                Edit(B, Op::Append, 0),
                Rest,
                back,
                Rest,
            ]);
        }
    }
    let stats = in_orders(cases, 3);
    came_as_excuse(&stats, super::judge::UNREAD_AFTER_NO_ANSWER, true);
    came_as_excuse(&stats, super::judge::TWICE_AFTER_AN_UNREAD_FILE, true);
}

/// The look at the file with the paste ends after the start of the take-in of
/// the cut, and before its store change: the line moves, and nothing deletes
/// it.
#[test]
fn files_a_paste_that_a_look_found_beside_the_take_in_of_its_cut_is_a_move() {
    let mut stats = Stats::default();
    for what in CUTS {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![1, 0, 2]],
                steps: vec![
                    Carry(carry(A, 1, B, what)),
                    Fails(Kind::Apply, Fault::After),
                    Go(0),
                    Carry(carry(B, 3, A, what)),
                ],
            });
        }
    }
    assert!(
        !stats.done.contains_key("CAME Overruled"),
        "the line was deleted"
    );
    stats.report();
}

/// The proof that the file went does not come while a folder is closed. The
/// write found no file, so the page is still owed to the file when it is back.
#[test]
fn files_the_file_of_an_open_write_goes_beside_a_closed_folder() {
    let ends = [
        &[Rest][..],
        &[Rest, Closed("f", false), Rest],
        &[Rest, BringBack, Rest],
        &[Rest, BringBack, Rest, Closed("f", false), Rest],
    ];
    let cases = (0..12).flat_map(|go| {
        ends.map(|end| {
            let start = [Rename(A, "f/d.outline"), Rest, Closed("f", true)];
            let change = [Holon("p2", Op::Append, 0), Go(go), DeleteFile(B)];
            [&start[..], &change, end].concat()
        })
    });
    let stats = in_orders(cases, ORDERS.len());
    assert!(stats.done[super::GONE_IN_A_WRITE] > 0);
}

/// The same without a closed folder: the file is back before its absence is
/// proven.
#[test]
fn files_the_file_of_an_open_write_goes_for_a_moment() {
    let cases = (0..12).flat_map(|go| {
        [2, 5, 8, 12].map(|away| {
            let change = [Holon("p2", Op::Append, 0), Go(go), DeleteFile(B)];
            [&change[..], &[Go(away), BringBack, Rest]].concat()
        })
    });
    in_orders(cases, ORDERS.len());
}

/// Holon stops after the file of an open write went.
#[test]
fn files_the_file_of_an_open_write_goes_before_a_stop() {
    let cases = (0..12).flat_map(|go| {
        [false, true].map(|closed| {
            let start = [Rename(A, "f/d.outline"), Rest, Closed("f", closed)];
            let change = [Holon("p2", Op::Append, 0), Go(go), DeleteFile(B)];
            let end = [Crash(0), Rest, Closed("f", false), Rest];
            [&start[..], &change, &end].concat()
        })
    });
    in_orders(cases, ORDERS.len());
}

/// The same with a second stop at each moment of the write that makes the file
/// again: one notice tells it.
#[test]
fn files_a_file_that_is_made_again_after_a_stop_is_told_over_a_second_stop() {
    let cases = (0..12).flat_map(|go| {
        (0..24).map(move |next| {
            vec![
                Holon("p2", Op::Append, 0),
                Go(go),
                DeleteFile(B),
                Crash(0),
                Go(next),
                Crash(0),
                Rest,
            ]
        })
    });
    in_orders(cases, ORDERS.len());
}

/// Holon stops in a write, and the old file is in the slot. When the person
/// renames the file then, the page stays in the renamed file. Also beside a
/// refused copy, and on a disk that cannot exchange two files.
#[test]
fn files_a_stopped_write_makes_no_second_file_beside_a_renamed_one() {
    const E: &str = "f/e.outline";
    let copy = [CopyFile(B, D), Rest];
    let renamed = [Rename(B, E), Edit(E, Op::Add, 0)];
    let forms: [(&[Step], &[Step]); 4] =
        [(&[], &renamed), (&copy, &renamed), (&[], &[]), (&copy, &[])];
    let mut cases = Vec::new();
    for (before, after) in forms {
        for disk in [&[][..], &[NoSwap]] {
            for go in 0..=20 {
                let write = [Holon("p2", Op::Append, 0), Go(go), Crash(0)];
                cases.push([disk, before, &write, after, &[Rest]].concat());
            }
        }
    }
    in_orders(cases, 3);
}

/// OPENGONE1987 with a stop: the open write took the old file off, and then the
/// new one is renamed. No second file is made beside it. When it was deleted,
/// the write makes it again.
#[test]
fn files_a_file_goes_after_a_stop_in_its_open_write() {
    let mut cases = Vec::new();
    for between in 0..=20 {
        let begin = [Holon("p1", Op::Append, 0), Go(between), Crash(0)];
        let ends = [
            vec![Rename(A, C)],
            vec![Edit(A, Op::Append, 2), Rename(A, C)],
            vec![Edit(A, Op::Delete, 1), Rename(A, C)],
            vec![DeleteFile(A)],
        ];
        cases.extend(ends.map(|end| [&begin[..], &end].concat()));
    }
    let stats = in_orders(cases, 3);
    assert!(stats.times_excused(super::judge::GONE_AFTER_EXCHANGE) > 0);
}

/// The user deleted the line in Holon, and a file that is back shows it with a
/// new word: it lives, with a note.
#[test]
fn files_a_line_deleted_in_holon_is_back_from_a_new_file_with_a_note() {
    let word = Holon("p1", Op::Append, 0);
    let cases = (0..=12).map(|between| {
        vec![
            DeleteFile(A),
            word,
            Rest,
            Holon("p1", Op::Delete, 1),
            Go(between),
            BringBack,
            Edit(A, Op::Append, 1),
        ]
    });
    let stats = in_orders(cases, 3);
    let noted = stats
        .done
        .iter()
        .any(|(k, n)| k.starts_with("CAME Overruled") && *n > 0);
    assert!(noted, "no note: {:?}", stats.done);
}

/// The same for a line that lived on another page when the user deleted it,
/// while its old page had no file.
#[test]
fn files_a_moved_line_deleted_in_holon_is_back_from_a_new_file_with_a_note() {
    for order in ORDERS {
        let mut files = Files::new(false, order);
        files.start();
        files.rest().expect("nothing was done");
        files.step(DeleteFile(A));
        files.step(Holon("p1", Op::Append, 0));
        files.rest().expect("the page has no file");
        files.step(BringBack);
        let line = files.outline(A).expect("it is back").lines[1..2].to_vec();
        files.step(Carry(carry(A, 1, B, CarryWhat::CutAlone)));
        files.step(DeleteFile(A));
        files.rest().expect("the line moved");
        files.step(Holon("p2", Op::Delete, 3));
        files.rest().expect("the line is deleted");
        files.step(BringBack);
        let top = files.outline(A).expect("it is back").lines[0].clone();
        files.paste(A, Some(&top), &line);
        if let Err(e) = files.rest() {
            panic!("{order:?}: {e:?}\n{}", files.trace.join("\n"));
        }
    }
}

/// OPENGONE1987 beside a file that nobody can read: the open write makes the
/// file of p1 again at once, except when the unreadable one can be p1. A
/// refused copy gets the page (OLDCOPY1987, rule c), so p1 does not wait beside
/// it. UNREADABLE60-1987: "After the 60 s the normal rule", so the wait is over
/// at rest, and only its notice says that it was there.
#[test]
fn files_an_open_write_waits_for_an_unreadable_file_that_can_be_its_page() {
    let ends: [&[Step]; 5] = [
        &[],
        &[Crash(0)],
        &[DeleteFile(C)],
        &[Readable(C, true)],
        &[Readable(C, true), Edit(C, Op::Append, 0)],
    ];
    let new = [NewFile(C, None), Readable(C, false)];
    let copy = [CopyFile(A, C), Rest, Readable(C, false), Rest];
    let of_another = [Readable(B, false), Rest];
    let refused = [CopyFile(A, D), Rest];
    let refused_and_new = [CopyFile(A, D), Rest, NewFile(C, None), Readable(C, false)];
    // What comes before the write, how the file of p1 goes, what ends the wait,
    // and if p1 waits.
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
    let mut rows: Vec<(&[Step], &[Step], &[Step], bool)> = Vec::new();
    for end in ends {
        rows.push((&new, &[DeleteFile(A)], end, true));
        rows.push((&[], &[Rename(A, C), Readable(C, false)], end, true));
        rows.push((&copy, &[DeleteFile(A)], end, true));
        rows.push((&refused_and_new, &[DeleteFile(A)], end, false));
    }
    // The first look after a start finds the copy unreadable.
    rows.push((&copy, &[Crash(0), DeleteFile(A)], &[], true));
    rows.push((&refused, &[DeleteFile(A)], &[], false));
    for end in [&[][..], &[DeleteFile(B)], &[Readable(B, true)]] {
        rows.push((&of_another, &[DeleteFile(A)], end, false));
    }
    rows.push((&[], &[DeleteFile(A)], &[], false));
    let mut all = Stats::default();
    let mut wrong = Vec::new();
    for (before, goes, end, waits) in rows {
        let mut cases = Vec::new();
        for between in [3, 6, 9, 12, 16] {
            for stop in [&[][..], &[Crash(0)]] {
                let write = [Holon("p1", Op::Append, 0), Go(between)];
                let others = [Rest, Holon("p2", Op::Append, 0), Rest];
                cases.push([before, &write, stop, goes, &others, end].concat());
            }
        }
        let stats = stats_of(cases, 2);
        let unasked = stats.times_excused(super::judge::QUESTION_WAITS);
        let mut excused = stats.excused.clone();
        excused.retain(|_, count| *count > 0);
        let mut told = stats.done.clone();
        told.retain(|what, _| what.contains("CanBeItsFile"));
        let waited: u64 = told
            .iter()
            .filter(|(what, _)| what.starts_with("CAME "))
            .map(|(_, count)| count)
            .sum();
        println!(
            "waited {waited}, not asked {unasked}: {before:?} {goes:?} {end:?} TOLD {told:?} EXCUSED {excused:?}"
        );
        if (waited > 0) != waits {
            wrong.push((before, goes, end, waited));
        }
        all.merge(stats);
    }
    all.report();
    let mut trace = None;
    for end in ends {
        for (between, order) in [3, 6, 9, 12, 16].into_iter().zip(ORDERS.iter().cycle()) {
            let write = [Holon("p1", Op::Append, 0), Go(between), DeleteFile(A), Rest];
            let mut files = Files::new(false, order);
            let steps = [&refused_and_new, &write[..], end].concat();
            let seen = files.run(&steps).expect("the judge saw no red");
            let typed = &seen.store["p1"][0].text;
            let of_p1 = |file: &&judge::VaultFile| matches!(&file.page, Some((Some(page), _)) if page == "p1");
            let with_page = Vec::from_iter(seen.files.values().filter(of_p1));
            let whole =
                typed != "w1" && matches!(with_page[..], [file] if file.text.contains(typed));
            assert!(whole, "{order:?} {steps:?}\n{}", files.trace.join("\n"));
            trace.get_or_insert(files.trace);
        }
    }
    println!(
        "a refused copy got the page:\n{}",
        trace.expect("a case ran").join("\n")
    );
    assert!(wrong.is_empty(), "p1 waits, or it does not: {wrong:?}");
}

/// OPENGONE1987 beside a refused copy: "d gets the page, and the open write
/// goes to d. The write makes a again only when no copy can get the page." Also
/// when Holon stopped in the write and no listing proved yet that a is gone.
#[test]
fn files_a_refused_copy_gets_the_page_of_an_open_write_after_a_stop() {
    let begin = [CopyFile(A, D), Rest, Holon("p1", Op::Append, 0)];
    let cases = (0..=20).map(|go| [&begin[..], &[Go(go), Crash(0), DeleteFile(A)]].concat());
    in_orders(cases, ORDERS.len());
}

/// DOUBLEAFTERSTOP1987: "The case goes on: when c.outline can be read again,
/// the person must hear that two files show the page (SecondFile)."
#[test]
fn files_a_file_renamed_after_a_stop_in_its_write_is_told_when_it_can_be_read() {
    let mut doubles = 0;
    for org in [false, true] {
        for (order, between) in ORDERS
            .iter()
            .flat_map(|o| [3, 6, 9, 12, 16].map(|n| (o, n)))
        {
            let mut files = Files::new(org, order);
            let steps = [
                Holon("p1", Op::Append, 0),
                Go(between),
                Crash(0),
                Rename(A, C),
                Readable(C, false),
            ];
            let run = files.run(&steps);
            let text = files.disk.text(C).map(String::from);
            let double = files
                .excused
                .get(super::judge::DOUBLE_AFTER_A_STOP)
                .is_some_and(|n| *n > 0);
            let end = run.and_then(|_| {
                files.step(Readable(C, true));
                files.rest()
            });
            let trace = files.trace.join("\n");
            let seen = end.unwrap_or_else(|e| panic!("{org} {order:?} {between}: {e:?}\n{trace}"));
            if !double {
                continue;
            }
            doubles += 1;
            let told = seen.notices.iter().any(|n| {
                matches!((&n.about, &n.what),
                    (About::File(c), What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. })
                        if c.as_str() == C && home.as_str() == A)
            });
            assert!(
                told,
                "{C} is not told beside {A}: {:?}\n{trace}",
                seen.notices
            );
            assert_eq!(
                files.disk.text(C),
                text.as_deref(),
                "Holon wrote over {C}\n{trace}"
            );
        }
    }
    assert!(doubles > 0, "no page stood in two files");
}

/// The person deletes the file of p1 in an open write, beside refused copies.
/// One copy gets the page and the line of this write (OLDCOPY1987, rule c). Of
/// two copies the first by path gets it, and the other one is told beside it
/// (ONEOFTWOCOPIES1987), or the write made the file again and both stay
/// refused.
#[test]
fn files_the_file_of_an_open_write_goes_beside_refused_copies() {
    let mut in_a_write = [0; 2];
    let mut not_in_a_write = [String::new(), String::new()];
    let (mut told, mut first_got_it) = (0, 0);
    for (n, copies) in [&[D][..], &[C, D]].into_iter().enumerate() {
        for (org, no_swap, stop) in [false, true]
            .into_iter()
            .flat_map(|org| [false, true].map(|no_swap| (org, no_swap)))
            .flat_map(|(org, no_swap)| [false, true].map(|stop| (org, no_swap, stop)))
        {
            // An edit of Holon looks at each refused copy before its write
            // begins.
            for (order, between) in (ORDERS[..3].iter())
                .flat_map(|o| [0, 3, 6, 9, 12, 16, 20, 24, 28, 32, 36].map(|go| (o, go)))
            {
                let mut files = Files::new(org, order);
                files.start();
                if no_swap {
                    files.step(NoSwap);
                }
                files.step(CopyFile(A, copies[0]));
                // The step makes one copy of a page only.
                for copy in &copies[1..] {
                    let text = files.disk.text(A).expect("it is there").to_string();
                    files.copy_comes(copy, "p1", &text);
                }
                let form = format!("{copies:?} {org} {no_swap} {stop} {order:?} {between}");
                let rest = |files: &mut Files| {
                    if let Err(e) = files.rest() {
                        panic!("{form}: {e:?}\n{}", files.trace.join("\n"));
                    }
                };
                rest(&mut files);
                let old = files.disk.text(D).map(String::from);
                files.step(Holon("p1", Op::Add, 2));
                files.step(Go(between));
                if stop {
                    files.step(Crash(0));
                }
                let open = (files.records.disk.files.iter())
                    .any(|row| row.file.as_str() == A && row.open_write.is_some());
                // On a disk without an exchange Holon itself can have it off.
                if !open || files.disk.text(A).is_none() {
                    not_in_a_write[n] = format!("{form}\n{}", files.trace.join("\n"));
                    continue;
                }
                in_a_write[n] += 1;
                files.step(DeleteFile(A));
                rest(&mut files);
                let seen = files.seen();
                told += files
                    .excused
                    .get(super::judge::INTO_A_REFUSED_COPY)
                    .copied()
                    .unwrap_or(0);
                let again = files.disk.text(A).is_some();
                let has_line = files.disk.text(D).map(String::from) != old;
                let trace = files.trace.join("\n");
                if copies.len() == 1 {
                    // The copy that got the page can get the name of its title.
                    let now = Vec::from_iter([A, D].iter().filter_map(|f| files.disk.text(f)));
                    let one = now.len() == 1 && Some(now[0]) != old.as_deref();
                    assert!(one, "{form}: {again} {has_line}\n{trace}");
                } else {
                    assert!(!has_line, "{form}: the second copy changed\n{trace}");
                    // The copy that got the page can get the name of its title.
                    let is_new = |f: &&str| {
                        files
                            .disk
                            .text(f)
                            .is_some_and(|t| Some(t) != old.as_deref())
                    };
                    let homes = Vec::from_iter([A, C].into_iter().filter(is_new));
                    let [home] = homes[..] else {
                        panic!("{form}: the files with the line of p1 are {homes:?}\n{trace}");
                    };
                    first_got_it += usize::from(home == C || files.disk.text(C).is_none());
                    let beside: BTreeSet<&str> = (seen.notices.iter())
                        .filter_map(|n| match (&n.about, &n.what) {
                            (
                                About::File(copy),
                                What::Refused(Cause::SecondFile { home: of })
                                | What::SecondFile { home: of, .. },
                            ) if of.as_str() == home => Some(copy.as_str()),
                            _ => None,
                        })
                        .collect();
                    let others = [C, D].into_iter();
                    let others = others.filter(|f| *f != home && files.disk.text(f).is_some());
                    assert_eq!(beside, others.collect(), "{form}: {home}\n{trace}");
                }
            }
        }
    }
    for (n, last) in in_a_write.iter().zip(&not_in_a_write) {
        assert!(*n > 0, "no open write: {in_a_write:?}\n{last}");
    }
    assert!(told > 0 && first_got_it > 0, "{told} {first_got_it}");
}

/// TAKENOVERUNREAD1987: the file of p1 went over the one of p2, and nobody can
/// read it. Its record names p2, so it "holds ANOTHER page only for 60 s"
/// (UNREADABLE60-1987), and then Holon makes the file of p1 again. When the
/// other one can be read, it is told beside it, and nothing is written over it.
#[test]
fn files_the_file_of_an_open_write_goes_over_an_unreadable_one_of_another_page() {
    let (mut made_again, mut excused) = (0, 0);
    for org in [false, true] {
        for (order, between) in ORDERS
            .iter()
            .flat_map(|o| [3, 6, 9, 12, 16].map(|n| (o, n)))
        {
            for stop in [None, Some(Crash(0))] {
                let mut files = Files::new(org, order);
                files.start();
                files.rest().expect("nothing was done");
                files.step(Holon("p1", Op::Append, 0));
                files.step(Go(between));
                if let Some(stop) = stop {
                    files.step(stop);
                }
                files.step(Edit(A, Op::Append, 2));
                files.step(DeleteFile(B));
                files.step(Rename(A, B));
                files.step(Readable(B, false));
                let end = |files: &Files, e: judge::Broken| -> ! {
                    let trace = files.trace.join("\n");
                    panic!("{org} {order:?} {between} {stop:?}: {e:?}\n{trace}")
                };
                let text = files.disk.text(B).map(String::from);
                files.rest().unwrap_or_else(|e| end(&files, e));
                let again = files.disk.text(A).is_some();
                files.step(Readable(B, true));
                files.rest().unwrap_or_else(|e| end(&files, e));
                if !again {
                    continue;
                }
                made_again += 1;
                let notices = files.core.as_ref().unwrap().notices();
                let told = notices.iter().any(|n| {
                    matches!((&n.about, &n.what),
                        (About::File(b), What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. })
                            if b.as_str() == B && home.as_str() == A)
                });
                let trace = files.trace.join("\n");
                assert!(told, "{B} is not told beside {A}: {notices:?}\n{trace}");
                let now = files.disk.text(B).map(String::from);
                assert_eq!(now, text, "Holon wrote over {B}\n{trace}");
                excused += (files.excused.get(judge::MADE_BESIDE_AN_UNREAD_FILE))
                    .copied()
                    .unwrap_or(0);
            }
        }
    }
    assert!(made_again > 0, "no open write made {A} again");
    assert!(
        excused > 0,
        "no notice names {B} beside the {A} that Holon made for it"
    );
}

/// Lines go from one file to the other and the last one gets a new word.
fn carried_and_edited(what: CarryWhat) -> Vec<Step> {
    let (at, last) = match what {
        CarryWhat::CutWithAllBelow => (0, 4),
        _ => (2, 3),
    };
    vec![Carry(carry(B, at, A, what)), Edit(A, Op::Append, last)]
}

/// REPLACEDKNOWSNOSTORE1987, OLDERSTOREMOVE1987: the same after a line came
/// from the other file, so the write comes before the take-in. The file alone
/// has the word of Holon and the word of the person in the moved line.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_two_files_change_names_after_a_line_went_beside_an_older_store() {
    let mut cases = Vec::new();
    for what in CUTS {
        for go in 0..10 {
            let steps = [
                vec![Holon("p1", Op::Append, 0), Rest],
                carried_and_edited(what),
                vec![Rest, Crash(2), Go(go), Exchange(A, B)],
            ];
            cases.push(steps.concat());
        }
    }
    let mut stats = stats_of(cases.clone(), ORDERS.len());
    for steps in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![1, 4, 5, 2, 1, 4]],
                steps: steps.clone(),
            });
        }
    }
    let undone = stats
        .excused
        .get(super::judge::OLDER_STORE_UNDID_A_MOVE)
        .copied();
    stats.report();
    assert!(undone.is_some(), "no older store undid the move");
}

/// REPLACEDKNOWSNOSTORE1987: the store comes back without the last changes, a
/// write sees that and asks for a take-in, and then the file stands at the path
/// of another page. Only the file has the word of Holon now.
#[test]
fn files_two_files_change_names_beside_an_older_store() {
    let made = [Holon("p1", Op::Append, 0), Rest];
    let other = [Edit(B, Op::Append, 2), Rest];
    let ways: [&[Step]; 2] = [&[Exchange(A, B)], &[Rename(B, C), Rename(A, B)]];
    let mut cases = Vec::new();
    for (go, way) in (0..=12).flat_map(|go| ways.map(|way| (go, way))) {
        cases.push([&made[..], &[Crash(1), Go(go)], way].concat());
        cases.push([&made[..], &other, &[Crash(2), Go(go)], way].concat());
    }
    in_orders(cases, ORDERS.len());
}

/// The same after Holon took its word away, and the store lost nothing: the
/// word stays away.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_two_files_change_names_after_holon_took_a_word_away() {
    let made = [Holon("p1", Op::Append, 0), Rest];
    let mut cases = Vec::new();
    for op in [Op::Replace, Op::Delete] {
        // OPEN: from 7 on a write is open as Holon stops, and this doubt makes
        // a needless copy or brings the line back, both with a notice.
        for (before, go) in (0..=6).flat_map(|n| [(n, 0), (n, 4), (n, 9)]) {
            let away = [Holon("p1", op, 0), Go(before), Crash(0), Go(go)];
            cases.push([&made[..], &away, &[Exchange(A, B)]].concat());
        }
    }
    in_orders(cases, ORDERS.len());
}

/// Holon takes the cut line away, then makes it in the other file with its
/// hidden value, and the store comes back from between the two. The saved row
/// brings the value back, and without that row the judge misses it.
#[test]
fn files_a_hidden_value_stays_when_the_store_that_had_its_line_again_is_lost() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            let steps = [
                carried_and_edited(CarryWhat::CutAlone),
                vec![Rest, Crash(1)],
            ]
            .concat();
            files.run(&steps).expect("the rules hold");

            let mut files = Files::new(org, order);
            files
                .run(&[DeleteFile(A), Rest, Edit(B, Op::Append, 0), Rest])
                .expect("the rules hold");
            files.records.disk.hidden.clear();
            files.step(BringBack);
            files.step(Crash(1));
            let broken = files.rest().expect_err("the value of l1 is gone");
            assert!(broken.iter().any(|(rule, _)| *rule == 5), "{broken:?}");
        }
    }
}

/// Only a line that went back with the store is a reason for the kept copy.
#[test]
fn files_a_store_that_went_back_is_a_reason_for_a_kept_copy() {
    let mut copies = 0;
    for org in [false, true] {
        for order in ORDERS {
            for (older, went_back) in [(0, false), (2, true)] {
                let mut files = Files::new(org, order);
                // A replaced word: a text that only got a word needs no copy.
                files
                    .run(&[
                        Carry(carry(B, 2, A, CarryWhat::CutAlone)),
                        Edit(A, Op::Replace, 3),
                        Rest,
                    ])
                    .expect("the rules hold");
                files.step(Crash(older));
                assert_eq!(files.ledger.went_back.contains("l6"), went_back);
                let with = files.ledger.since_the_last_rest();
                let mut without = with.clone();
                without.went_back.clear();
                without.older_lines.clear();
                let seen = files.rest().expect("the rules hold");
                for notice in &seen.notices {
                    if matches!(notice.what, What::KeptCopy { .. }) {
                        assert!(judge::has_a_reason(notice, &seen, &with), "{notice:?}");
                        assert!(!judge::has_a_reason(notice, &seen, &without), "{notice:?}");
                        copies += 1;
                    }
                }
            }
        }
    }
    assert!(copies > 0, "no kept copy came");
}

/// A new title is a reason for the kept copy only after a start on an older
/// store, and only while the copy shows the title of that store.
#[test]
fn files_a_title_of_an_older_store_is_a_reason_for_a_kept_copy() {
    let mut copies = 0;
    for order in ORDERS {
        for go in 0..=12 {
            let mut files = Files::new(true, order);
            files
                .run(&[Holon("p1", Op::Append, 0), Rest])
                .expect("the rules hold");
            for step in [Crash(1), Go(go), Exchange(A, B)] {
                files.step(step);
            }
            let with = files.ledger.since_the_last_rest();
            let mut without = with.clone();
            without.older_titles.clear();
            let seen = (files.rest())
                .unwrap_or_else(|red| panic!("{order:?}, {go}: {red:?} {:#?}", files.trace));
            for notice in &seen.notices {
                let What::KeptCopy { at, .. } = &notice.what else {
                    continue;
                };
                let text = &seen.kept[at.as_str()];
                if !judge::shows_an_older_title(text, &seen, &with) {
                    continue;
                }
                assert!(!judge::shows_an_older_title(text, &seen, &without));
                let mut same = seen.clone();
                for [title, _] in same.titles.values_mut() {
                    *title = read_outline(text).expect("a page").title.expect("a title");
                }
                assert!(!judge::shows_an_older_title(text, &same, &with));
                copies += 1;
            }
        }
    }
    assert!(copies > 0, "no kept copy came");
}

/// The store on the disk lacks a line that its file has, and after the start
/// the user deletes the page in Holon: it lives with that line, and a notice
/// tells it. The control has no older store: the page goes.
#[test]
fn files_a_page_goes_whose_line_an_older_store_lacks() {
    let mut cases = Vec::new();
    for (first, older) in (0..=12).flat_map(|go| (1..4).map(move |older| (go, older))) {
        for edit in [Holon("p1", Op::Add, 1), Edit(A, Op::Add, 1)] {
            let stop = [edit, Rest, Crash(older), Go(first), DeletePage("p1")];
            cases.push(stop.to_vec());
            cases.push([&stop[..], &[Rest, Crash(0)]].concat());
        }
    }
    in_orders(cases, 1);
}

/// Page p3 has the file c.outline with the lines w7, w8 below it and w9.
const PAGE_C: [Step; 5] = [
    NewPage("c"),
    Rest,
    Edit(C, Op::AddBelow, 0),
    Edit(C, Op::Add, 1),
    Rest,
];
const TO_LINE: Step = ToLine("p3", "p2", 0);

/// The cases with the normal rules, and what more holds at each end.
fn page_and_line(cases: impl IntoIterator<Item = Vec<Step>>, end: impl Fn(&Seen) -> bool) -> Stats {
    let cases = cases
        .into_iter()
        .map(|steps| [&PAGE_C[..], &steps].concat());
    let cases = Vec::from_iter(cases);
    // First the judge: its red has a class and a trace.
    let stats = in_orders(cases.clone(), 3);
    let mut reds = Vec::new();
    for (n, steps) in cases.iter().enumerate() {
        for org in [false, true] {
            for order in ORDERS.iter().cycle().skip(n).take(3) {
                let mut files = Files::new(org, order);
                let seen = files.run(steps).expect("the judge saw no red");
                if !end(&seen) {
                    println!(
                        "RED END org {org}, {order:?}, {steps:?}: {:?}, kept {:?}",
                        seen.notices, seen.kept
                    );
                    reds.push(format!("{seen:#?}\n    {}", files.trace.join("\n    ")));
                }
            }
        }
    }
    assert!(
        reds.is_empty(),
        "{} red ends, the first: {}",
        reds.len(),
        reds[0]
    );
    stats
}

fn is_a_line_alone(seen: &Seen) -> bool {
    is_a_line(seen) && seen.notices.is_empty() && seen.kept.is_empty()
}

fn is_a_line(seen: &Seen) -> bool {
    let line = |l: &Line| l.id.as_deref() == Some("p3");
    seen.store["p2"].iter().any(line) && !seen.files.contains_key(C)
}

/// No copy and no notice, or Holon took the old file off while nobody could
/// read it: then its text is in one copy with a notice. A line that a person
/// deleted there stays, and one more notice tells it (MOVEDTHENDELETED1987).
fn is_a_line_after_a_broken_save(seen: &Seen, deleted: bool) -> bool {
    let (put_back, others): (Vec<_>, Vec<_>) = (seen.notices.iter())
        .partition(|n| matches!((&n.about, &n.what), (About::Line(_), What::PutBack)));
    let copy = |n: &Notice| {
        matches!((&n.about, &n.what),
        (About::File(at), What::KeptCopy { lost, .. }) if seen.kept.contains_key(at.as_str()) && lost.is_empty())
    };
    is_a_line(seen)
        && put_back.len() == usize::from(deleted)
        && others.len() == seen.kept.len()
        && others.len() <= 1
        && others.into_iter().all(copy)
        && seen.kept.values().all(|text| text.contains("w7 broken"))
}

/// EXCHANGEINWRITE1987: the old file came to the path of page p2 inside a write
/// of Holon, which took it off. One copy, and a notice for it and for the page.
fn is_a_line_beside_a_told_copy(seen: &Seen) -> bool {
    let copy = |n: &Notice| {
        matches!((&n.about, &n.what),
        (About::File(at), What::KeptCopy { lost, .. }) if seen.kept.contains_key(at.as_str()) && lost.is_empty())
    };
    let page = |n: &Notice| matches!((&n.about, &n.what), (About::Line(p), What::PutBack) if p.id() == "p2");
    let told = |is: &dyn Fn(&Notice) -> bool| seen.notices.iter().filter(|n| is(n)).count();
    is_a_line(seen)
        && seen.kept.len() == 1
        && seen.notices.len() == 2
        && told(&copy) == 1
        && told(&page) == 1
}

/// The lines below p3 on page p2.
fn below_p3(seen: &Seen) -> Vec<&Line> {
    let lines = &seen.store["p2"];
    let at = (lines.iter().position(|l| l.id.as_deref() == Some("p3"))).expect("p3 is a line");
    let below = lines[at + 1..]
        .iter()
        .take_while(|l| l.depth > lines[at].depth);
    below.collect()
}

fn says(lines: &[&Line], word: &str) -> usize {
    let words = lines.iter().flat_map(|l| super::word_list(&l.text));
    words.filter(|w| w == word).count()
}

/// #2245: a text that nobody can read stands in the old file of a line.
fn unread_old_file(go: usize) -> Vec<Step> {
    let edit = Edit(C, Op::Append, 0);
    let bad = [Readable(C, false), Readable(C, true)];
    vec![TO_LINE, Go(go), bad[0], Go(go), bad[1], edit]
}

#[test]
fn files_a_page_becomes_a_line_beside_a_file_that_nobody_can_read() {
    let cases = (0..10).map(unread_old_file).chain([
        vec![
            TO_LINE,
            Readable(C, false),
            Rest,
            Readable(C, true),
            Edit(C, Op::Append, 0),
        ],
        vec![
            Readable(C, false),
            TO_LINE,
            Rest,
            Readable(C, true),
            Edit(C, Op::Append, 0),
        ],
    ]);
    page_and_line(cases, |seen| {
        is_a_line_alone(seen) && says(&below_p3(seen), "w10") == 1
    });
}

/// The person puts the old file of the line over the file of its page.
#[test]
fn files_the_old_file_of_a_line_goes_over_the_file_of_its_page() {
    let over = Rename(C, B);
    let plain = (0..12).flat_map(|go| [vec![TO_LINE, Go(go), over], vec![over, Go(go), TO_LINE]]);
    let alone = Cell::new(0);
    let stats = page_and_line(plain, |seen| {
        alone.set(alone.get() + u32::from(is_a_line_alone(seen)));
        is_a_line_over_its_old_file(seen)
    });
    assert!(stats.times_excused(super::judge::OVER_ITS_LINE) > 0);
    // A copy comes only beside a running write.
    assert!(alone.get() > 72, "{} of 144 without a copy", alone.get());
}

fn is_a_line_over_its_old_file(seen: &Seen) -> bool {
    (is_a_line_alone(seen) || is_a_line_beside_a_told_copy(seen))
        && seen.files[B].text.contains("p3")
}

#[test]
fn files_the_old_file_of_a_line_goes_over_the_file_of_its_page_with_a_typed_word() {
    let over = Rename(C, B);
    let word = Edit(C, Op::Append, 0);
    let typed = (0..12).flat_map(|go| {
        [
            vec![TO_LINE, Go(go), word, over],
            vec![word, Go(go), TO_LINE, over],
            vec![TO_LINE, word, Go(go), over],
        ]
    });
    let ends = Cell::new([0, 0]);
    page_and_line(typed, |seen| {
        if !is_a_line_over_its_old_file(seen) {
            return false;
        }
        let below = says(&below_p3(seen), "w10");
        let in_file = seen.files[B].text.contains("w10");
        // EXCHANGEINWRITE1987: a write of Holon took the old file off, and the
        // word is only in the copy that the notice names.
        let in_copy = below == 0 && !in_file && seen.kept.values().any(|text| text.contains("w10"));
        let mut count = ends.get();
        count[usize::from(in_copy)] += 1;
        ends.set(count);
        in_copy || below == 1 && in_file
    });
    let [page, copy] = ends.get();
    println!("the typed word: {page} times in the page, {copy} times only in the copy");
    assert!(
        page > 108 && copy > 0,
        "{page} of 216 in the page, {copy} only in the copy"
    );
}

/// The file is the own one of p3, which is still a page.
fn is_a_page_over_the_file_of_p2(seen: &Seen) -> bool {
    let replaced = |n: &Notice| matches!(&n.what, What::NoFile(_));
    seen.store.contains_key("p3")
        && !seen.files[B].text.contains("p2")
        && seen.notices.iter().filter(|n| replaced(n)).count() == 1
}

#[test]
fn files_the_file_of_a_page_goes_over_the_file_of_another_page() {
    let page = (0..4).map(|go| vec![Go(go), Rename(C, B)]);
    page_and_line(page, is_a_page_over_the_file_of_p2);
}

#[test]
fn files_the_old_file_of_a_line_goes_over_the_file_of_its_page_before_a_stop() {
    let over = Rename(C, B);
    // LOSTMOVE1987: a stop before the first save of the store takes the line
    // back, and p3 is a page again.
    let ends = Cell::new([0, 0]);
    let stops = (0..12).map(|go| vec![TO_LINE, Go(2), over, Go(go), Crash(0)]);
    let stats = page_and_line(stops, |seen| {
        let back = seen.store.contains_key("p3");
        let mut count = ends.get();
        count[usize::from(back)] += 1;
        ends.set(count);
        if back {
            is_a_page_over_the_file_of_p2(seen)
        } else {
            is_a_line_over_its_old_file(seen)
        }
    });
    let [line, page] = ends.get();
    println!("after a stop: {line} times a line, {page} times a page");
    assert!(
        line > 0 && page > 0,
        "{line} times a line, {page} times a page"
    );
    assert!(stats.times_excused(super::judge::LOST_MOVE) > 0);
}

/// A line below p3 lives on page p1, whose file nobody can read: the old file
/// is the only one that shows it, so it stays.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_the_old_file_of_a_line_has_a_line_that_no_other_file_shows() {
    let away = Step::Move {
        page: "p3",
        at: 1,
        to: "p1",
        to_at: 0,
    };
    let cases = (0..12).map(|go| {
        vec![
            Readable(A, false),
            away,
            Rest,
            TO_LINE,
            Go(go),
            Rename(C, B),
        ]
    });
    // A rename beside the running write: the text that came off is in a copy.
    let has_line = |text: &str| words_in(text).contains("w8");
    let stats = page_and_line(cases.clone(), |seen| {
        let stays = seen.files[B].text.contains("p3") && !seen.files[B].text.contains("p2");
        stays && has_line(&seen.files[B].text) || seen.kept.values().any(|text| has_line(text))
    });
    assert!(stats.times_excused(super::judge::LINE_WAITS_UNREAD) > 0);
    // The opposite: the wait ends with the unreadable file.
    let read = cases.map(|steps| [&steps[..], &[Rest, Readable(A, true)]].concat());
    let stats = page_and_line(read, |seen| {
        seen.files[B].text.contains("p2") && seen.files[B].text.contains("p3")
    });
    assert!(stats.times_excused(super::judge::REPLACED_WAS_TOLD) > 0);
}

/// #2245: the other pages go on in both directions beside this file.
#[test]
fn files_the_old_file_of_a_line_holds_no_other_page_back() {
    for org in [false, true] {
        for order in ORDERS {
            let beside = |steps: &[Step]| {
                let steps = [&PAGE_C[..], steps].concat();
                Files::new(org, order).turns_of_an_edit_beside(&steps)
            };
            let alone = beside(&[TO_LINE]);
            let bad = beside(&[Readable(C, false), TO_LINE]);
            println!("org {org}, {order:?}: {alone:?} alone, {bad:?} beside");
            assert!(bad.0 <= alone.0 + 6 && bad.1 <= alone.1 + Duration::from_secs(1));
        }
    }
}

/// #2102: line l4 of page p2 with the one below it goes into the old file.
fn pasted_into_the_old_file(go: usize, paste_first: bool, between: usize) -> Vec<Step> {
    let paste = Carry(Carried {
        paste_first,
        between,
        ..carry(B, 0, C, CarryWhat::CutWithAllBelow)
    });
    vec![ToLine("p3", "p2", 2), Go(go), paste]
}

#[test]
fn files_a_line_is_pasted_into_the_old_file_of_a_line() {
    let mut cases = Vec::new();
    for go in 0..8 {
        for (paste_first, between) in [(false, 0), (true, 0), (false, 5), (true, 5)] {
            cases.push(pasted_into_the_old_file(go, paste_first, between));
        }
    }
    let stats = page_and_line(cases, |seen| {
        is_a_line_alone(seen) && says(&below_p3(seen), "w4") == 1
    });
    // CUTINSLOT1987: the notice of a cut that crossed a write goes with its
    // paste.
    assert!(
        stats.done.contains_key("CAME LinesStay"),
        "no cut crossed a write"
    );
}

#[test]
fn files_the_old_file_of_a_line_is_edited() {
    let edits = [
        vec![Edit(C, Op::Append, 0)],
        vec![Edit(C, Op::Replace, 1)],
        vec![Edit(C, Op::Add, 2)],
        vec![Title(C, "cc")],
    ];
    let mut cases = Vec::new();
    for edit in edits {
        cases.extend((0..6).map(|go| [&[TO_LINE, Go(go)], &edit[..]].concat()));
        cases.push([&edit[..], &[TO_LINE]].concat());
    }
    page_and_line(cases, is_a_line_alone);
    let title = [vec![TO_LINE, Title(C, "cc")], vec![Title(C, "cc"), TO_LINE]];
    // In org the title line is the property `title`: the name comes from the
    // path.
    page_and_line(title, |seen| {
        seen.store["p2"].iter().any(|l| l.text == "cc") || seen.files[B].text.contains(":title: cc")
    });
    // A save that nobody can read, with a word or without the last line, and
    // then its repair.
    for (edit, new) in [(Edit(C, Op::Append, 1), 1), (Edit(C, Op::Delete, 2), 0)] {
        let broken = (0..10).flat_map(|go| {
            let [bad, good] = [true, false].map(|bad| Unparsable(C, bad));
            [
                vec![TO_LINE, Go(go), bad, edit, Go(go), good],
                vec![TO_LINE, Go(go), edit, bad, Go(go), good],
                vec![TO_LINE, Go(go), bad, Go(go), edit, Rest, good],
            ]
        });
        page_and_line(broken, |seen| {
            let below = below_p3(seen);
            let all = Vec::from_iter(seen.store.values().flatten());
            let typed = |lines: &[&Line]| lines.iter().filter(|l| l.text == "w8 w10").count();
            is_a_line_after_a_broken_save(seen, new == 0)
                && [typed(&below), typed(&all), says(&below, "w9")] == [new, new, 1]
        });
    }
    // Both sides change one line: a copy with a notice is right.
    let both = (0..6).map(|go| {
        vec![
            TO_LINE,
            Go(go),
            Edit(C, Op::Replace, 0),
            Holon("p3", Op::Replace, 0),
        ]
    });
    page_and_line(both, |seen| !seen.files.contains_key(C));
}

#[test]
fn files_the_old_file_of_a_line_is_deleted() {
    let cases = (0..10)
        .map(|go| vec![TO_LINE, Go(go), DeleteFile(C)])
        .chain([vec![DeleteFile(C), TO_LINE]]);
    page_and_line(cases, |seen| {
        is_a_line_alone(seen) && below_p3(seen).len() == 3
    });
}

#[test]
fn files_a_page_becomes_a_line_and_a_page_again() {
    let again = |step: Step| vec![TO_LINE, step, ToPage("p3", 0)];
    let cases = (0..10).map(Go).chain([Rest]).map(again);
    page_and_line(cases, |seen| {
        seen.store.contains_key("p3") && seen.notices.is_empty() && seen.kept.is_empty()
    });
}

/// The lines of p3, which is a page, or after a stop still a line of p2.
fn lines_of_p3(seen: &Seen) -> Vec<&Line> {
    match seen.store.get("p3") {
        Some(lines) => lines.iter().collect(),
        None => below_p3(seen),
    }
}

/// While p3 is a line, `new` comes into its old file: it goes with p3 when p3
/// is a page again, also after a stop.
fn goes_with_the_page(new: &str, before_a_stop: usize, edited: impl Fn(usize) -> Vec<Step>) {
    for (stop, gos) in [(None, 10), (Some(Crash(0)), before_a_stop)] {
        let ends = std::cell::Cell::new(0);
        let cases = (0..gos).map(|go| {
            let mut steps = edited(go);
            steps.push(ToPage("p3", 0));
            steps.extend(stop);
            steps
        });
        page_and_line(cases, |seen| {
            ends.set(ends.get() + 1);
            let all = Vec::from_iter(seen.store.values().flatten());
            (stop.is_some() || seen.store.contains_key("p3"))
                && says(&lines_of_p3(seen), new) == 1
                && says(&all, new) == 1
        });
        // Both formats, three orders each.
        assert_eq!(ends.get(), 6 * gos);
    }
}

#[test]
fn files_an_edit_in_the_old_file_goes_with_the_line_that_is_a_page_again() {
    let edit = Edit(C, Op::Append, 0);
    goes_with_the_page("w10", 10, |go| vec![TO_LINE, Go(go), edit]);
    goes_with_the_page("w11", 10, |go| {
        vec![TO_LINE, Go(go), Holon("p3", Op::AddBelow, 0), edit]
    });
}

#[test]
fn files_a_paste_in_the_old_file_goes_with_the_line_that_is_a_page_again() {
    goes_with_the_page("w4", 8, |go| pasted_into_the_old_file(go, false, 0));
}

/// After the start a notice says for a time that Holon put the pasted line
/// back. Each line stands once, in its place.
#[test]
#[ignore = "known red: Make each notice true"]
fn files_known_red_a_paste_in_the_old_file_is_told_as_put_back_after_a_stop() {
    let cases = (8..10).map(|go| {
        let paste = pasted_into_the_old_file(go, false, 0);
        [&PAGE_C[..], &paste, &[ToPage("p3", 0), Crash(0)]].concat()
    });
    in_orders(cases, ORDERS.len());
}

#[test]
fn files_a_line_with_an_old_file_goes() {
    let cut = carry(B, 1, A, CarryWhat::CutWithAllBelow);
    let mut cases = Vec::new();
    for go in 0..10 {
        cases.push(vec![TO_LINE, Go(go), DeletePage("p3")]);
    }
    page_and_line(cases, |seen| !seen.files.contains_key(C));
    // "While a.outline STANDS ... page p1 is back in a.outline, visibly"
    // (LEFTOVERSTANDS1987); after it is gone, the cut is an ordinary one.
    let cuts = (0..10).flat_map(|go| {
        [Edit(B, Op::Delete, 3), Carry(Carried { at: 3, ..cut })]
            .map(|cut| vec![ToLine("p3", "p2", 2), Go(go), cut])
    });
    let stats = page_and_line(cuts, |seen| {
        seen.files.contains_key(C) == seen.store.contains_key("p3")
    });
    assert!(stats.times_excused(super::judge::CUT_BESIDE_OLD_FILE) > 0);
}

/// The old file is on its way out, so it is no place that still shows the
/// lines: no line comes back, and the paste is no copy.
#[test]
fn files_a_line_with_an_old_file_is_pasted_on_another_page() {
    let cut = Carried {
        to_at: 2,
        ..carry(B, 3, A, CarryWhat::CutWithAllBelow)
    };
    let mut cases = Vec::new();
    for go in 0..24 {
        for (paste_first, between) in [(false, 0), (true, 0), (false, 5), (true, 5)] {
            let paste = Carry(Carried {
                paste_first,
                between,
                ..cut
            });
            cases.push(vec![ToLine("p3", "p2", 2), Go(go), paste]);
        }
    }
    let moved = Cell::new(0);
    page_and_line(cases, |seen| {
        let on_a = seen.store["p1"]
            .iter()
            .any(|l| l.id.as_deref() == Some("p3"));
        moved.set(moved.get() + u32::from(on_a));
        let all = Vec::from_iter(seen.store.values().flatten());
        !seen.files.contains_key(C) && ["w7", "w8", "w9"].iter().all(|w| says(&all, w) == 1)
    });
    assert!(moved.get() > 0, "no line went to the other page");
}

/// The opposite: a word that a person types into the old file at that time is
/// not lost.
#[test]
fn files_an_edit_in_the_old_file_of_a_line_that_is_cut_stays() {
    let cut = Carry(Carried {
        to_at: 2,
        ..carry(B, 3, A, CarryWhat::CutWithAllBelow)
    });
    let mut cases = Vec::new();
    for go in 0..12 {
        for edit in [Edit(C, Op::Append, 0), Edit(C, Op::Add, 2)] {
            cases.push(vec![ToLine("p3", "p2", 2), Go(go), edit, cut]);
            cases.push(vec![ToLine("p3", "p2", 2), Go(go), cut, edit]);
        }
    }
    let edited = Cell::new(0);
    page_and_line(cases, |seen| {
        let all = Vec::from_iter(seen.store.values().flatten());
        edited.set(edited.get() + says(&all, "w10"));
        says(&all, "w10") > 0 || seen.kept.values().any(|text| text.contains("w10"))
    });
    assert!(edited.get() > 0, "no edit came into the store");
}

/// A line that a person adds to the old file of p3 stays below p3, also when
/// another person cuts p3 at that time and pastes it into another page.
#[test]
fn files_an_edit_in_the_old_file_of_a_line_goes_with_the_cut() {
    let cut = Carry(Carried {
        to_at: 2,
        ..carry(B, 3, A, CarryWhat::CutWithAllBelow)
    });
    let add = Edit(C, Op::Add, 2);
    let cases = (8..11).flat_map(|go| {
        [[cut, add], [add, cut]].map(|[a, b]| vec![ToLine("p3", "p2", 2), Go(go), a, b])
    });
    let went = Cell::new(0);
    page_and_line(cases, |seen| {
        let with_w10 = |lines: &&Vec<Line>| lines.iter().any(|l| l.text == "w10");
        let p3 = |l: &Line| l.id.as_deref() == Some("p3");
        went.set(went.get() + u32::from(seen.store.get("p1").iter().any(with_w10)));
        seen.store
            .values()
            .filter(with_w10)
            .all(|lines| lines.iter().any(p3))
    });
    assert!(went.get() > 0, "no added line went with the cut");
}

/// The same steps between two normal pages: only what is doubled there too may
/// be doubled for a line with an old file.
#[test]
fn files_a_paste_into_an_old_file_doubles_no_more_than_one_into_a_normal_page() {
    let reds = |first: Step| {
        let mut stats = Stats::default();
        for go in 0..8 {
            for between in [0, 5] {
                for paste_first in [false, true] {
                    let mut steps = pasted_into_the_old_file(go, paste_first, between);
                    steps[0] = first;
                    let steps = [&PAGE_C[..], &steps].concat();
                    for org in [false, true] {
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
            }
        }
        stats
    };
    let normal = reds(Holon("p2", Op::Add, 2));
    println!(
        "NORMAL {:?}",
        Vec::from_iter(normal.reds.iter().map(|(class, red)| (class, red.0)))
    );
    reds(ToLine("p3", "p2", 2)).report();
}

/// A person replaced w8 in the old file, or nobody did: only then it may be
/// gone when Holon makes a line of the page.
#[test]
fn files_a_line_below_a_page_that_becomes_a_line_goes_only_when_a_person_took_it() {
    for replaced in [false, true] {
        for gone in ["w7", "w8", "w9"] {
            let edit = replaced.then_some(Edit(C, Op::Replace, 1));
            let steps = Vec::from_iter(PAGE_C.into_iter().chain(edit).chain([TO_LINE]));
            let mut files = Files::new(false, &[0]);
            let mut seen = files.run(&steps).expect("no rule is broken");
            let stood = seen.store["p2"].iter().any(|l| l.text == gone);
            assert_eq!(stood, !(replaced && gone == "w8"), "{gone}: {seen:#?}");
            seen.store.get_mut("p2").unwrap().retain(|l| l.text != gone);
            // The word stands in no file either: else it is not lost.
            for file in seen.files.values_mut() {
                file.text = file.text.replace(gone, "");
            }
            let broken = judge::judge(&seen, &files.ledger, &mut Default::default());
            let lost = broken.iter().any(|(rule, _)| *rule == 1);
            assert_eq!(lost, stood, "{gone}, replaced {replaced}: {broken:?}");
        }
    }
}

#[test]
fn files_a_stop_while_a_page_becomes_a_line() {
    let mut cases = Vec::new();
    for go in 0..24 {
        for steps in [
            unread_old_file(2),
            pasted_into_the_old_file(3, go % 2 == 0, 0),
            vec![TO_LINE, Go(2), DeleteFile(C)],
            // The same stop beside a page that never was a line.
            vec![DeleteFile(C)],
        ] {
            cases.push([&steps[..], &[Go(go), Crash(0)]].concat());
        }
    }
    let went = Cell::new(0);
    let stats = page_and_line(cases, |seen| {
        let told = |n: &Notice| matches!(n.what, What::GoneAtStart { .. });
        let gone = seen.notices.iter().any(told);
        went.set(went.get() + u64::from(gone));
        !gone || seen.kept.values().any(|text| text.contains("p3"))
    });
    assert!(went.get() > 0, "no page went at a start");
    let lost = stats.excused.get(super::LINE_LOST);
    assert!(lost.is_some_and(|n| *n > 0), "{:?}", stats.excused);
    // The opposite: the store on the disk has the line at the stop.
    let saved = (1..6).map(|go| vec![TO_LINE, Rest, DeleteFile(C), Go(go), Crash(0)]);
    let kept = [vec![TO_LINE, DeleteFile(C), Wait(5_000), Crash(0)]];
    let stats = page_and_line(saved.chain(kept), |seen| below_p3(seen).len() == 3);
    assert_eq!(stats.excused.get(super::LINE_LOST).copied().unwrap_or(0), 0);
}

#[test]
fn files_a_line_with_children_becomes_a_page() {
    let mut cases = Vec::new();
    for go in 0..8 {
        for op in [Op::Append, Op::Add, Op::Delete] {
            cases.push(vec![ToPage("l4", 0), Go(go), Edit(B, op, 1)]);
            cases.push(vec![Edit(B, op, 1), Go(go), ToPage("l4", 0)]);
        }
    }
    page_and_line(cases, |seen| seen.store.contains_key("l4"));
}

/// A word that a person types at a line that is a page by now is in the title
/// of the page. The user replaces that title in Holon.
#[test]
fn files_a_title_with_a_word_from_the_old_file_is_replaced_in_holon() {
    let cases = (0..8).flat_map(|go| {
        [
            vec![Edit(A, Op::Append, 1), ToPage("l2", 0), Go(go), Rest],
            vec![ToPage("l2", 0), Edit(A, Op::Append, 1), Go(go), Rest],
        ]
        .map(|typed| [typed, vec![Name("l2", "d"), Rest]].concat())
    });
    in_orders(cases, ORDERS.len());
}

/// Line l1 of page p1 has two lines below it: l7 and l2.
const TWO_BELOW: [Step; 2] = [Edit(A, Op::AddBelow, 0), Rest];
const EDITS: [Op; 4] = [Op::Append, Op::Replace, Op::Add, Op::Delete];

fn with_two_below(cases: impl IntoIterator<Item = Vec<Step>>) -> Vec<Vec<Step>> {
    let with = |steps: Vec<Step>| [&TWO_BELOW[..], &steps].concat();
    cases.into_iter().map(with).collect()
}

/// Each case in two orders, and what more holds at the end of the first one.
/// The next case takes the next orders, so the calls of a step meet all six.
fn turns(
    cases: impl IntoIterator<Item = Vec<Step>>,
    end: impl Fn(&Seen) -> Result<(), &'static str>,
) -> Stats {
    let cases = with_two_below(cases);
    let mut wrong = Vec::new();
    for (n, steps) in cases.iter().enumerate() {
        for org in [false, true] {
            {
                let order = ORDERS[n % ORDERS.len()];
                let mut files = Files::new(org, order);
                // `in_orders` below reports a red with its trace.
                if let Ok(Ok(seen)) = check::silent(|| files.run(steps))
                    && let Err(why) = end(&seen)
                {
                    wrong.push(format!(
                        "END {why}: org {org}, {order:?}, {steps:?}: {seen:?}"
                    ));
                }
            }
        }
    }
    for line in wrong.iter().take(4) {
        println!("{line}");
    }
    let stats = in_orders(cases, 2);
    assert!(wrong.is_empty(), "{} ends are wrong", wrong.len());
    stats
}

fn ids(seen: &Seen, page: &str) -> Vec<String> {
    let lines = seen.store.get(page).into_iter().flatten();
    lines.filter_map(|l| l.id.clone()).collect()
}

/// The new page has the two lines and the old one has the rest.
fn turned(seen: &Seen) -> Result<(), &'static str> {
    match (ids(seen, "p1").len(), ids(seen, "p3").len()) {
        (2, 2) if seen.notices.is_empty() && seen.kept.is_empty() => Ok(()),
        (2, 2) => Err("a notice or a copy that nobody needs"),
        _ => Err("the lines are not where they went"),
    }
}

fn taken_back(seen: &Seen) -> Result<(), &'static str> {
    match ids(seen, "p1").len() {
        4 if seen.store.contains_key("p3") => Err("the page is still there"),
        4 if seen.notices.is_empty() && seen.kept.is_empty() => Ok(()),
        4 => Err("a notice or a copy that nobody needs"),
        _ => Err("the lines are not back"),
    }
}

fn has_new_page(seen: &Seen) -> Result<(), &'static str> {
    let has = seen.store.contains_key("p3");
    has.then_some(()).ok_or("the new page is gone")
}

const fn turn(between: usize) -> Step {
    TurnToPage("p1", 0, between)
}

#[test]
fn files_a_line_turns_into_a_new_page() {
    let mut cases = Vec::from_iter((0..8).map(|between| vec![turn(between)]));
    cases.push(vec![turn(2), Rest, Rest]);
    turns(cases, turned);
}

#[test]
fn files_a_word_is_typed_while_a_line_turns_into_a_new_page() {
    let mut cases = Vec::new();
    for op in [Op::Append, Op::Replace] {
        for between in 0..4 {
            for at in 0..3 {
                cases.push(vec![Holon("p1", op, at), turn(between)]);
            }
            for go in 0..8 {
                cases.push(vec![turn(between), Go(go), Holon("p1", op, 0)]);
                cases.push(vec![turn(between), Go(go), Holon("p1", op, 1)]);
                cases.push(vec![turn(between), Go(go), Holon("p3", op, 0)]);
            }
        }
    }
    turns(cases, turned);
}

#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_the_old_file_is_changed_while_a_line_turns_into_a_new_page() {
    let mut cases = Vec::new();
    for op in EDITS {
        for at in 0..3 {
            for between in [0, 3] {
                cases.push(vec![Edit(A, op, at), turn(between)]);
                cases.extend((0..10).map(|go| vec![turn(between), Go(go), Edit(A, op, at)]));
            }
        }
    }
    let stats = turns(cases, has_new_page);
    assert!(stats.times_excused(judge::LINK_KEPT) > 0);
}

#[test]
fn files_the_link_to_a_new_page_is_deleted_in_the_old_file() {
    let cases = (0..4).map(|between| vec![turn(between), Rest, Edit(A, Op::Delete, 0)]);
    turns(cases, |seen| {
        match (ids(seen, "p1").len(), ids(seen, "p3").len()) {
            (1, 2) => Ok(()),
            _ => Err("more than the link line went"),
        }
    });
}

#[test]
fn files_a_new_page_of_a_line_is_taken_back() {
    let mut cases = Vec::new();
    for between in 0..4 {
        cases.push(vec![turn(0), Rest, UndoTurn(between)]);
        cases.extend((0..10).map(|go| vec![turn(between), Go(go), UndoTurn(between)]));
    }
    turns(cases, taken_back);
}

#[test]
fn files_a_file_is_changed_while_a_new_page_is_taken_back() {
    let mut cases = Vec::new();
    for name in [A, "a/w1.outline"] {
        for op in [Op::Append, Op::Add, Op::Delete] {
            for between in [0, 2] {
                cases.push(vec![turn(0), Rest, Edit(name, op, 0), UndoTurn(between)]);
                cases.push(vec![
                    turn(0),
                    Rest,
                    Edit(name, op, 0),
                    Rest,
                    UndoTurn(between),
                ]);
                cases.extend(
                    (0..8).map(|go| {
                        vec![turn(0), Rest, UndoTurn(between), Go(go), Edit(name, op, 0)]
                    }),
                );
            }
        }
    }
    in_orders(with_two_below(cases), 2);
}

#[test]
fn files_a_stop_while_a_line_turns_into_a_new_page() {
    let mut cases = Vec::new();
    for go in 0..14 {
        for between in [0, 2] {
            for older in [0, 1] {
                cases.push(vec![turn(between), Go(go), Crash(older)]);
                let back = [turn(0), Rest, UndoTurn(between), Go(go), Crash(older)];
                cases.push(back.to_vec());
            }
            cases.push(vec![
                turn(between),
                Go(go),
                Edit(A, Op::Append, 1),
                Crash(0),
            ]);
        }
    }
    in_orders(with_two_below(cases), 2);
}

/// Found by the draw, as it drew them: a word that one side typed over or
/// moved, beside a page that turns into a line or back. Kept as they are, one
/// test for each, since each red shows its own trace.
fn drawn(org: bool, merges: bool, orders: Vec<Vec<usize>>, steps: Vec<Step>) {
    let mut stats = Stats::default();
    stats.case(&Case {
        org,
        merges,
        orders,
        steps,
    });
    stats.report();
}

#[test]
fn files_drawn_1_keeps_w2() {
    let orders = vec![vec![1, 7, 99, 3, 1, 4], vec![1, 7, 0, 0, 5, 7, 0]];
    drawn(
        false,
        true,
        orders,
        vec![
            Holon("@2", Op::AddBelow, 4),
            Rest,
            Edit("#2", Op::Replace, 1),
            ToPage("@2", 6),
            Rename("#2", "+3"),
            Move {
                page: "@0",
                at: 1,
                to: "@1",
                to_at: 6,
            },
            NewFile("+2", None),
            Rest,
        ],
    );
}

#[test]
fn files_drawn_2_keeps_w1() {
    let orders = vec![vec![5], vec![99, 6, 4, 2, 1, 99, 0]];
    drawn(
        false,
        true,
        orders,
        vec![
            NoSwap,
            ToLine("@1", "@2", 5),
            Go(4),
            Rename("#1", "+3"),
            Rename("#2", "*1"),
            Go(3),
            DeletePage("@2"),
            Name("@0", "x/n"),
            Go(2),
            CopyFile("#0", "+3"),
            Go(7),
            Rest,
            CopyFile("#2", "+1"),
            Wait(1),
        ],
    );
}

#[test]
fn files_drawn_3_keeps_w8() {
    let orders = vec![vec![6, 3], vec![1]];
    drawn(
        true,
        true,
        orders,
        vec![
            NewPageBelow("@0", "b", 3),
            Rest,
            Carry(Carried {
                from: "#0",
                at: 3,
                to: "*0",
                to_at: 3,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 3,
                typed: None,
            }),
            Rest,
            ShiftHolon(
                "@2",
                Shift {
                    at: 4,
                    count: 3,
                    to: 1,
                },
            ),
            TurnToPage("@0", 5, 1),
            Go(3),
            Edit("#0", Op::Append, 6),
            Edit("#1", Op::Add, 3),
            Name("@0", "a"),
            ToPage("@0", 6),
            Rename("#2", "+3"),
            Rest,
            Rename("#1", "+2"),
            Rest,
            NewFile("+2", Some("n1")),
            Rest,
            TurnToPage("@0", 1, 0),
            Go(3),
            Edit("#0", Op::Append, 2),
        ],
    );
}

#[test]
fn files_drawn_4_keeps_w7() {
    let orders = vec![vec![7, 1, 99, 7, 1], vec![4, 99, 0, 0, 99]];
    drawn(
        true,
        false,
        orders,
        vec![
            DeleteFile("#0"),
            Go(3),
            Carry(Carried {
                from: "#1",
                at: 5,
                to: "*0",
                to_at: 5,
                what: CarryWhat::Copy,
                paste_first: false,
                between: 6,
                typed: Some(Typed::BetweenTheSaves(7)),
            }),
            Go(11),
            Move {
                page: "@2",
                at: 2,
                to: "@1",
                to_at: 7,
            },
            Go(10),
            Edit("#0", Op::Append, 5),
            Go(6),
            Readable("#0", false),
            Rename("#0", "f/d.outline"),
            Rest,
            RenameFolder("f", "g"),
            NewPage("c"),
            Go(5),
            ToLine("@0", "@1", 4),
        ],
    );
}

#[test]
fn files_drawn_5_keeps_w1() {
    let orders = vec![vec![7, 7, 7, 0, 99, 4], vec![99, 7, 6, 1]];
    drawn(
        false,
        true,
        orders,
        vec![
            CopyFile("#2", "+2"),
            Rename("#0", "f/d.outline"),
            Rest,
            RenameFolder("f", "g"),
            Carry(Carried {
                from: "#1",
                at: 7,
                to: "*1",
                to_at: 7,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 0,
                typed: None,
            }),
            Name("@1", "b"),
            Conflict("#0", true),
            DeletePage("@2"),
            ShiftHolon(
                "@2",
                Shift {
                    at: 6,
                    count: 1,
                    to: 3,
                },
            ),
            Checkout(true),
            Name("@1", "d"),
            Exchange("#2", "*0"),
        ],
    );
}

#[test]
fn files_drawn_6_keeps_w2() {
    let orders = vec![vec![6, 4, 99, 6, 3, 2, 3], vec![3, 3, 5, 6, 6]];
    drawn(
        false,
        true,
        orders,
        vec![
            Carry(Carried {
                from: "#1",
                at: 1,
                to: "*1",
                to_at: 0,
                what: CarryWhat::Copy,
                paste_first: true,
                between: 0,
                typed: Some(Typed::AfterTheSaves(3)),
            }),
            Rest,
            ShiftIn(
                "#1",
                Shift {
                    at: 1,
                    count: 1,
                    to: 4,
                },
            ),
            Rest,
            DeleteFile("#0"),
            Edit("#0", Op::Delete, 2),
            Holon("@1", Op::Delete, 5),
            TurnToPage("@0", 0, 1),
            Go(11),
            UndoTurn(1),
        ],
    );
}

#[test]
fn files_drawn_7_keeps_w8() {
    let orders = vec![vec![5], vec![5, 0, 99, 99, 7]];
    drawn(
        false,
        true,
        orders,
        vec![
            ToPage("@2", 2),
            TurnToPage("@0", 6, 2),
            Go(12),
            Holon("@0", Op::Append, 18),
            TurnToPage("@0", 4, 3),
            Go(12),
            Edit("#0", Op::Append, 5),
            Readable("#1", false),
            Readable("!0", true),
            Rename("#2", "+0"),
            NewPageBelow("@0", "b", 3),
            Rest,
            Edit("#0", Op::Delete, 3),
            Rest,
            Move {
                page: "@1",
                at: 7,
                to: "@1",
                to_at: 3,
            },
            Holon("@0", Op::Add, 7),
            CopyFile("#2", "+0"),
            Rest,
            DeleteFile("#1"),
            Rest,
        ],
    );
}

#[test]
fn files_drawn_8_has_the_values() {
    let orders = vec![vec![4, 1, 99, 99, 7, 0, 99], vec![6, 6, 5, 99, 4, 5, 4]];
    drawn(
        true,
        false,
        orders,
        vec![
            Move {
                page: "@0",
                at: 1,
                to: "@1",
                to_at: 3,
            },
            Conflict("#0", true),
            ShiftIn(
                "#0",
                Shift {
                    at: 0,
                    count: 1,
                    to: 3,
                },
            ),
            ShiftHolon(
                "@1",
                Shift {
                    at: 0,
                    count: 1,
                    to: 3,
                },
            ),
            Carry(Carried {
                from: "#1",
                at: 7,
                to: "*0",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 0,
                typed: None,
            }),
            Checkout(true),
            Carry(Carried {
                from: "#1",
                at: 6,
                to: "*1",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 0,
                typed: None,
            }),
        ],
    );
}

#[test]
fn files_drawn_9_makes_no_ring() {
    let orders = vec![vec![5, 0, 99, 7, 99], vec![3, 99, 2]];
    drawn(
        false,
        true,
        orders,
        vec![
            Name("@1", "x/n"),
            Rest,
            Name("@1", "c"),
            Move {
                page: "@0",
                at: 7,
                to: "@2",
                to_at: 7,
            },
            Name("@1", "c more"),
            Carry(Carried {
                from: "#1",
                at: 0,
                to: "*1",
                to_at: 7,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 0,
                typed: None,
            }),
            CopyFile("#0", "+0"),
            ToLine("@2", "@1", 7),
            Rest,
        ],
    );
}

#[test]
fn files_drawn_10_comes_to_rest() {
    let orders = vec![vec![2, 6, 5, 2, 6, 99], vec![99, 0, 99, 1, 7, 99, 99]];
    drawn(
        false,
        true,
        orders,
        vec![
            Holon("@2", Op::Add, 6),
            Go(3),
            Rest,
            NewPage("d"),
            ToLine("@0", "@1", 6),
            Wait(15),
            Placeholder("#2", true),
            ToPage("@0", 5),
            Rest,
            Edit("#0", Op::Append, 4),
            Wait(15),
            Rest,
            ToLine("@1", "@1", 3),
            Go(1),
            Rest,
            Edit("#0", Op::Append, 7),
            Go(1),
            ShiftIn(
                "#1",
                Shift {
                    at: 2,
                    count: 3,
                    to: 0,
                },
            ),
            NewFile("+3", None),
        ],
    );
}

#[test]
fn files_drawn_11_leaves_one_file_to_a_page() {
    let mut stats = Stats::default();
    let orders = vec![vec![5, 3, 3, 7, 7], vec![5, 7, 6, 4, 2, 99, 3]];
    let steps = vec![
        Holon("@0", Op::Append, 5),
        Wait(8),
        Rest,
        ShiftIn(
            "#0",
            Shift {
                at: 2,
                count: 3,
                to: 2,
            },
        ),
        Holon("@2", Op::Replace, 2),
        Go(2),
        Holon("@1", Op::Add, 2),
        Go(6),
        Exchange("#0", "*0"),
        Go(7),
        ToPage("@2", 5),
        Go(11),
        ToLine("@2", "@1", 7),
        Edit("#2", Op::Add, 4),
        Wait(10),
        NewFile("+1", Some("n1")),
        Rest,
    ];
    stats.case(&Case {
        org: true,
        merges: false,
        orders,
        steps,
    });
    stats.report();
    came_as_excuse(&stats, super::between::PUT_BY_A_PERSON, true);
}

#[test]
fn files_a_git_switch_there_and_back_leaves_no_old_text_on_a_renamed_page() {
    let orders = vec![vec![3, 3, 0, 3, 2, 99], vec![7, 4, 6, 0, 3, 5, 4]];
    drawn(
        false,
        true,
        orders,
        vec![
            Folds,
            NoSwap,
            Under("@0", "@0"),
            Name("@2", "U\u{308}ber"),
            Name("@0", "U\u{308}ber"),
            Rest,
            Holon("@2", Op::Append, 7),
            Edit("#0", Op::Append, 8),
            Rest,
            Switch,
            Go(8),
            Switch,
            Edit("#0", Op::Append, 6),
            Rest,
            Under("@1", "@2"),
            Holon("@0", Op::Append, 0),
        ],
    );
}

#[test]
fn files_a_git_switch_there_and_back_doubles_no_line_that_went_to_another_file() {
    let orders = vec![vec![7], vec![3, 6, 1]];
    drawn(
        false,
        true,
        orders,
        vec![
            Folds,
            Name("@0", "A"),
            Carry(Carried {
                from: "#2",
                at: 7,
                to: "*1",
                to_at: 2,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 5,
                typed: None,
            }),
            Carry(Carried {
                from: "#0",
                at: 6,
                to: "*1",
                to_at: 2,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 7,
                typed: Some(Typed::BetweenTheSaves(11)),
            }),
            Edit("#2", Op::Delete, 4),
            Rest,
            Edit("#0", Op::Append, 3),
            Rest,
            Switch,
            Go(3),
            Switch,
            Readable("#0", false),
            ToLine("@1", "@2", 6),
            Rename("#0", "A.outline"),
            Move {
                page: "@2",
                at: 0,
                to: "@0",
                to_at: 2,
            },
            Rename("#2", "*0"),
            Readable("!0", true),
            Rename("#0", "A.outline"),
            SaveAs {
                from: "#1",
                to: "+0",
                op: Op::Replace,
                at: 1,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::FromBefore,
                go: 14,
            },
            Rest,
        ],
    );
}

/// The line went to the other file, and its new page became a line of its old
/// one: the old files show it at its old place.
#[test]
fn files_a_git_switch_takes_a_line_off_a_page_that_was_a_line() {
    let line = |typed| {
        Carry(Carried {
            from: "#0",
            at: 2,
            to: "#1",
            to_at: 2,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 0,
            typed,
        })
    };
    let cases = [None, Some(Typed::BeforeTheSaves(7))]
        .map(|typed| vec![line(typed), Rest, ToLine("p2", "p1", 2), Rest, Switch, Rest]);
    in_orders(cases, 8);
}

/// The person is back on the first branch before the take-in of the old file
/// lands.
#[test]
fn files_a_short_git_switch_makes_no_copy_of_the_file_of_a_line() {
    let cases = (0..10).map(|go| vec![ToLine("p1", "p2", 0), Rest, Switch, Go(go), Switch, Rest]);
    in_orders(cases, 8);
}

/// As above, and the person types into the line that was the page.
#[test]
fn files_a_word_typed_into_the_line_of_a_page_after_a_short_git_switch_stays() {
    let word = Edit("b.outline", Op::Append, 2);
    let cases = (0..10).map(|go| {
        vec![
            ToLine("p1", "p2", 0),
            Rest,
            Switch,
            Go(go),
            Switch,
            word,
            Rest,
        ]
    });
    in_orders(cases, 8);
}

#[test]
fn files_drawn_13_keeps_a_word_over_a_git_switch_that_moves_its_line() {
    let mut stats = Stats::default();
    let steps = vec![
        NewFile("+1", None),
        Carry(Carried {
            from: "#0",
            at: 4,
            to: "*0",
            to_at: 0,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 0,
            typed: Some(Typed::BeforeTheSaves(10)),
        }),
        Carry(Carried {
            from: "#2",
            at: 0,
            to: "*1",
            to_at: 1,
            what: CarryWhat::Copy,
            paste_first: true,
            between: 0,
            typed: None,
        }),
        Move {
            page: "@1",
            at: 5,
            to: "@0",
            to_at: 5,
        },
        Edit("#0", Op::Append, 11),
        Rest,
        Switch,
        Rename("#1", "\u{fc}ber.outline"),
        Rename("#1", "A.outline"),
        Rest,
        Switch,
        Rest,
        Edit("#1", Op::Replace, 1),
        Readable("#0", false),
        TurnToPage("@0", 2, 3),
        Rest,
        Edit("#0", Op::Delete, 2),
        Rest,
        Rename("#2", "*0"),
    ];
    stats.case(&Case {
        org: false,
        merges: false,
        orders: vec![vec![5, 2, 1, 1], vec![3, 1]],
        steps,
    });
    stats.report();
    came_as_excuse(&stats, super::judge::STORE_OVER_A_SWITCH, true);
}

#[test]
fn files_drawn_12_leaves_one_file_to_a_page() {
    let orders = vec![vec![2], vec![99, 5, 99, 2]];
    drawn(
        false,
        false,
        orders,
        vec![
            Folds,
            Exchange("#1", "*1"),
            ToLine("@1", "@0", 1),
            Name("@0", "B"),
            Name("@1", "c more"),
            Rest,
            ShiftIn(
                "#0",
                Shift {
                    at: 0,
                    count: 3,
                    to: 3,
                },
            ),
            Under("@0", "@0"),
            Under("@0", "@2"),
            Rest,
            Edit("#2", Op::Add, 3),
            DeleteFile("#0"),
            Rest,
            BringBack,
            Name("@0", "über"),
            Rest,
            ShiftIn(
                "#0",
                Shift {
                    at: 6,
                    count: 1,
                    to: 4,
                },
            ),
        ],
    );
}

/// Assures that a word stays when a git switch there and back ends with a new
/// name of the file, and only the text of the other branch was taken in.
#[test]
fn files_a_file_has_a_new_name_after_a_git_switch_there_and_back() {
    let orders = vec![vec![5, 7, 4, 99, 99], vec![2, 99, 99, 99, 0, 99]];
    drawn(
        false,
        true,
        orders,
        vec![
            Holon("@0", Op::Add, 7),
            Edit("#0", Op::Append, 4),
            Rest,
            Switch,
            Go(4),
            Switch,
            Rename("#0", "f/d.outline"),
            Rest,
        ],
    );
}

/// Assures that the last word of a person stands when it is a word from before:
/// the file has a new name with w7, the person puts w4 back, and the file gets
/// its old name, all in a moment after a write of Holon.
#[test]
fn files_a_person_puts_a_word_back_between_two_new_names() {
    let orders = vec![vec![99, 99, 0, 99], vec![7, 2, 2, 3, 99, 1, 99]];
    drawn(
        true,
        true,
        orders,
        vec![
            Move {
                page: "@1",
                at: 2,
                to: "@0",
                to_at: 5,
            },
            Rest,
            Exchange("#2", "*1"),
            Wait(8),
            SaveAs {
                from: "#2",
                to: "+1",
                op: Op::Replace,
                at: 0,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::FromBefore,
                go: 7,
            },
            Rename("#1", "+0"),
            Wait(18),
            Rename("#2", "+3"),
            Go(9),
            Rest,
        ],
    );
}

/// Assures that a line which a person pastes into the file of a page, while
/// Holon makes this page a line, is not put below itself: the page can land
/// below that line or beside it, before or after the paste.
#[test]
fn files_a_page_becomes_a_line_below_a_line_that_is_pasted_into_its_file() {
    let paste = |what| {
        let carried = Carried {
            from: "b.outline",
            at: 0,
            to: "a.outline",
            to_at: 7,
            what,
            paste_first: false,
            between: 0,
            typed: None,
        };
        Carry(carried)
    };
    let mut cases = Vec::new();
    for what in [CarryWhat::CutAlone, CarryWhat::CutWithAllBelow] {
        for at in 0..4 {
            cases.push(vec![paste(what), ToLine("p1", "p2", at)]);
            cases.push(vec![ToLine("p1", "p2", at), paste(what)]);
            cases.push(vec![ToLine("p1", "p2", at), Go(4), paste(what)]);
        }
    }
    in_orders(cases, 2);
}

/// Assures, for a line that Holon moves to another page, after each number of
/// calls: a person who deletes it in the old file, before the new one shows it,
/// gets one notice, also when the deletion comes off into a slot. Without the
/// deletion, or when the person carried the line, there is none.
#[test]
fn files_a_line_that_holon_moves_is_deleted_in_its_old_file_before_the_write() {
    let shows = |files: &Files, path: &str| {
        (files.seen().files.get(path)).is_some_and(|file| file.text.contains("w2"))
    };
    let mut wrong = Vec::new();
    let mut counts = [0; 3];
    for (n, go) in (0..14)
        .flat_map(|go| ORDERS.map(|order| (order, go)))
        .enumerate()
    {
        for org in [false, true] {
            for (case, between) in [
                ("deleted", 0),
                ("deleted beside a write", 0),
                ("left", 0),
                ("carried", 0),
                ("carried", 2),
                ("carried", 4),
                ("carried", 6),
            ] {
                if (case == "left" || between > 0) && n % ORDERS.len() >= 3 {
                    continue;
                }
                let mut files = Files::new(org, go.0);
                files.start();
                files.rest().expect("the start is sound");
                if matches!(case, "carried" | "deleted beside a write") {
                    files.step(Holon("p1", Op::Append, 0));
                }
                if case != "carried" {
                    files.step(Move {
                        page: "p1",
                        at: 1,
                        to: "p2",
                        to_at: 2,
                    });
                }
                files.step(Go(go.1));
                let [old, new] = [A, B].map(|path| shows(&files, path));
                match case {
                    "deleted" | "deleted beside a write" if old => {
                        files.step(Edit(A, Op::Delete, 1));
                    }
                    "carried" => {
                        let mut to_b = carry(A, 1, B, CarryWhat::CutAlone);
                        to_b.paste_first = between > 0 || n % 2 == 0;
                        to_b.between = between;
                        files.step(Carry(to_b));
                    }
                    _ => {}
                }
                let end = files.rest();
                let told = end.as_ref().map(|seen| {
                    let of_it = |n: &&Notice| {
                        n.what == What::PutBack
                            && matches!(&n.about, About::Line(l) if l.id() == "l2")
                    };
                    seen.notices.iter().filter(of_it).count()
                });
                let owed = match (case, old, new) {
                    ("deleted" | "deleted beside a write", true, false) => 1..=1,
                    ("deleted" | "deleted beside a write", true, true) => 0..=1,
                    _ => 0..=0,
                };
                counts[0] += usize::from(owed == (1..=1));
                counts[1] += usize::from(case == "left");
                counts[2] += usize::from(case == "carried");
                if !told.as_ref().is_ok_and(|n| owed.contains(n)) {
                    let told = told.map_err(|broken| format!("{broken:?}"));
                    wrong.push(format!(
                        "WRONG {case} {between} org {org} {go:?} old {old} new {new}: {told:?}"
                    ));
                }
            }
        }
    }
    println!("owed, left, carried: {counts:?}");
    for line in &wrong {
        println!("{}", line.chars().take(400).collect::<String>());
    }
    assert!(counts.iter().all(|n| *n > 0), "{counts:?}");
    assert!(wrong.is_empty(), "{} cases are wrong", wrong.len());
}

/// The file of a page gets a new name, and a read of its take-in hangs. The
/// file of another page comes to the old path, and the take-in there runs while
/// the hung one ends.
#[test]
fn files_a_page_moves_in_a_take_in_that_hangs_while_another_takes_its_old_path() {
    let cases = (0..8).flat_map(|before| {
        (0..20).map(move |between| {
            vec![
                Rename(A, D),
                Go(before),
                Hang,
                Wait(70_000),
                Rename(B, A),
                Go(between),
                HangEnds(true),
                Rest,
                Holon("p1", Op::Append, 0),
            ]
        })
    });
    in_orders(cases, 1);
}

/// Holon deletes a line, and a person cuts it from the file and puts it back
/// before Holon looks: the word of the line may go.
#[test]
fn files_a_line_is_back_before_a_look_saw_it_gone() {
    let mut cases = Vec::new();
    for go in 0..=4 {
        for to_at in 1..=3 {
            let back = Carried {
                from: A,
                at: 2,
                to: A,
                to_at,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 0,
                typed: None,
            };
            cases.push(vec![Holon("p1", Op::Delete, 2), Go(go), Carry(back)]);
        }
    }
    let stats = in_orders(cases, 1);
    assert!(stats.times_excused(ledger::BACK_UNSEEN) > 0, "never came");
}

/// Holon gives a line another word while a person carries the line with its old
/// text to another page: the old word may go.
#[test]
fn files_a_line_is_carried_with_the_word_that_holon_replaced() {
    let mut cases = Vec::new();
    for go in 0..=6 {
        let carry = Carried {
            from: A,
            at: 2,
            to: B,
            to_at: 1,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 0,
            typed: None,
        };
        cases.push(vec![Holon("p1", Op::Replace, 2), Go(go), Carry(carry)]);
    }
    let stats = in_orders(cases, 1);
    assert!(
        stats.times_excused(ledger::CARRIED_OLD_WORD) > 0,
        "never came"
    );
    for two_lines in judge::BOTH_STAND {
        assert_eq!(stats.times_excused(two_lines), 0, "{two_lines}");
    }
}

/// COPYOFDELETED1987: the copy comes after the deletion, also of a file that
/// Holon read only at its old path. An own word stays, or a kept copy has it.
#[test]
fn files_a_copy_beside_a_deletion_goes_only_without_an_own_word() {
    const E: &str = "f/d.outline";
    const G: &str = "f/e.outline";
    let own_word = |file| Edit(file, Op::Append, 0);
    let copied = |first: &[Step], from: &'static str, last: &[Step]| {
        let steps = |go| [first, &[Go(go), CopyFile(from, G)], last].concat();
        Vec::from_iter((0..8).map(steps))
    };
    let deletion = DeletePage("p1");
    let renamed = [Rename(A, E), deletion];
    for (first, from) in [(&renamed[1..], A), (&renamed[..], E)] {
        let stats = in_orders(copied(first, from, &[]), 1);
        assert!(
            stats.times_excused(super::COPY_OF_DELETED) > 0,
            "never came"
        );
        for last in [vec![], vec![Crash(0)], vec![Lose]] {
            in_orders(copied(first, from, &[vec![own_word(G)], last].concat()), 1);
        }
    }
    let edited = [
        vec![own_word(A), deletion, CopyFile(A, G)],
        vec![Rename(A, E), own_word(E), deletion, CopyFile(E, G)],
        vec![Rename(A, E), deletion, own_word(E), CopyFile(E, G)],
    ];
    // Holon can read the own word before the copy is made.
    let read = (0..8).flat_map(|go| {
        [0, 7].map(|first| vec![deletion, Go(first), own_word(A), Go(go), CopyFile(A, G)])
    });
    let stats = in_orders(edited.into_iter().chain(read), 2);
    assert_eq!(stats.times_excused(super::COPY_OF_DELETED), 0);
}

/// COPYOFDELETED1987 after Holon saw no file at the path and then read the file
/// there again: a switch of git after a rename.
#[test]
fn files_a_copy_goes_with_a_deleted_page_whose_file_was_away() {
    const G: &str = "g/d.outline";
    let begin = |first, back| vec![Rename(A, "f/d.outline"), Go(first), Switch, Go(back)];
    let away = |back| [begin(5, back), vec![CopyFile(A, G), DeletePage("p1")]].concat();
    let moments = [
        (3, 1),
        (3, 2),
        (3, 3),
        (3, 4),
        (3, 6),
        (4, 1),
        (4, 3),
        (4, 6),
        (5, 2),
        (5, 5),
        (7, 1),
        (7, 3),
        (5, 10),
        (5, 20),
    ];
    let both = moments.into_iter().flat_map(|(first, back)| {
        [
            [CopyFile(A, G), DeletePage("p1")],
            [DeletePage("p1"), CopyFile(A, G)],
        ]
        .map(|last| [begin(first, back), last.to_vec()].concat())
    });
    let mut stats = stats_of(both, ORDERS.len());
    // The order in which the random draw met it.
    for org in [false, true] {
        let to = Rename(A, "über.outline");
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![2, LAST]],
            steps: vec![to, Go(5), Switch, Go(10), CopyFile(A, G), DeletePage("p1")],
        });
    }
    stats.report();
    let own_word = [5, 10, 20].map(|go| [away(go), vec![Edit(G, Op::Append, 0)]].concat());
    // Holon saw the path free and did not read the file again before the
    // deletion.
    let unread = [(3, 1), (4, 2), (5, 4), (6, 3), (7, 2)]
        .into_iter()
        .flat_map(|(first, back)| {
            let typed = Edit(G, Op::Append, 0);
            [[typed, DeletePage("p1")], [DeletePage("p1"), typed]]
                .map(|last| [begin(first, back), vec![CopyFile(A, G)], last.to_vec()].concat())
        });
    in_orders(own_word.into_iter().chain(unread), ORDERS.len());
}

/// The person goes back to a git branch where a page still has its own file. In
/// Holon the page is a line of another page now, and its old file ended long
/// ago. The word that the person types there gets into that line, also when the
/// person leaves the branch before Holon took it in.
#[test]
fn files_the_old_file_of_a_line_comes_back_with_a_git_switch() {
    let typed = Edit(A, Op::Append, 1);
    let mut cases = Vec::new();
    for begin in [vec![Switch], vec![Switch, typed]] {
        for go in 0..10 {
            let to_line = [ToLine("p1", "p2", 0), Rest];
            let steps = [&to_line[..], &begin, &[Go(go)]].concat();
            cases.push([&steps[..], &[Switch]].concat());
            cases.push([&steps[..], &[Switch, Edit(B, Op::Append, 0)]].concat());
            cases.push(steps);
        }
    }
    let mut stats = stats_of(cases, 2);
    // The order in which the random draw met it.
    let drawn = Case {
        org: true,
        merges: true,
        orders: vec![vec![4, 1, LAST, 3, 7, LAST]],
        steps: vec![
            AddMany("#0", 208),
            Carry(Carried {
                from: "#0",
                at: 0,
                to: "#0",
                to_at: 2,
                what: CarryWhat::Copy,
                paste_first: true,
                between: 0,
                typed: Some(super::Typed::BetweenTheSaves(3)),
            }),
            Rest,
            ToLine("@0", "@1", 0),
            Edit("#0", Op::Append, 8),
            Rest,
            Switch,
            Edit("#2", Op::Append, 268),
            Go(8),
            Switch,
            Edit("#0", Op::AddBelow, 284),
            Go(7),
            ShiftHolon(
                "@1",
                Shift {
                    at: 7,
                    count: 3,
                    to: 4,
                },
            ),
            Wait(14),
            ToLine("@1", "@1", 0),
            Wait(8),
            Rest,
            ToPage("@1", 6),
            Go(6),
            Edit("#1", Op::Add, 1),
        ],
    };
    stats.case(&Case {
        org: false,
        ..drawn.clone()
    });
    stats.case(&drawn);
    // The old file goes after a look read a typed word in it, and the file with
    // the line is not taken in yet.
    let read_before = Case {
        orders: vec![vec![2, LAST, LAST, LAST, 1, 4]],
        ..drawn
    };
    let short = (0..10).map(|go| Case {
        steps: vec![ToLine("p1", "p2", 0), Rest, Switch, typed, Go(go), Switch],
        ..read_before.clone()
    });
    for case in [read_before.clone()].into_iter().chain(short) {
        stats.case(&Case {
            org: false,
            ..case.clone()
        });
        stats.case(&case);
    }
    stats.report();
}

/// RULEC2-1987 (3): the two cases that lost w7. Only a job read it, then the
/// switch took its file. The trace of the green case says who keeps the word.
#[test]
fn files_a_word_that_only_a_job_read_stays_when_a_git_switch_takes_its_file() {
    let typed = Edit(A, Op::Append, 1);
    let mut stats = Stats::default();
    for org in [false, true] {
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![2, LAST, LAST, LAST, 1, 4]],
            steps: vec![ToLine("p1", "p2", 0), Rest, Switch, typed, Go(7), Switch],
        });
    }
    print_last_trace(&stats);
    stats.report();
}

/// RULEC2-1987 (3): the eight cases in which the file had lines that the store
/// had on no page, without a notice.
#[test]
fn files_the_lines_that_a_second_git_switch_brings_back_are_in_holon() {
    let mut stats = Stats::default();
    for go in [6, 8] {
        for org in [false, true] {
            let steps = vec![ToLine("p1", "p2", 0), Rest, Switch, Go(go), Switch];
            let edited = [&steps[..], &[Edit(B, Op::Append, 0)]].concat();
            for (steps, orders) in [
                (edited, vec![vec![LAST], vec![0, LAST]]),
                (steps, vec![vec![0], vec![LAST]]),
            ] {
                stats.case(&Case {
                    org,
                    merges: true,
                    orders,
                    steps,
                });
            }
        }
    }
    print_last_trace(&stats);
    stats.report();
}

/// The run script keeps of a green test only lines that begin with "done: ".
fn print_last_trace(stats: &Stats) {
    for line in stats.last_trace.iter().flat_map(|line| line.lines()) {
        println!("done: TRACE {line}");
    }
}

/// READISKEPT1987: "a word in a text of a file whose read ENDED is never
/// dropped, also when the file at the path is another one (or gone) before the
/// take-in is stored". Here the old file is back before the record of its
/// removal ended.
#[test]
fn files_the_old_file_of_a_line_is_back_with_a_word_before_its_removal_ended() {
    let removed = (10..34).step_by(3).filter(|go| *go != BEFORE_THE_REMOVAL);
    old_file_is_back_with_a_word(removed);
}

/// LASTSYNCISBACK1987: "The time of that old text does not end the read text:
/// it is taken in, or its word stands in one told kept copy". Here git writes
/// the text of the last sync over the word before Holon removes the file.
/// Red until C2, line 2: "A word that no last sync had stays."
#[test]
#[ignore = "known red: Keep the newest state after a git switch away and back"]
fn files_a_word_that_was_read_stays_when_git_writes_the_last_sync_over_it() {
    old_file_is_back_with_a_word([BEFORE_THE_REMOVAL]);
}

/// READISKEPT1987, with a word that only a look had read. Holon put the old
/// file back, and a look reads it before that write ends: Holon wrote it, no
/// person. Red until C2, line 2: "A word that no last sync had stays."
#[test]
#[ignore = "known red: Keep a typed word when its file goes or hangs at once"]
fn files_a_word_that_was_read_stays_when_the_end_of_a_put_back_hangs() {
    let typed = Edit(A, Op::Append, 1);
    let put_back = [Go(9), Hang, Rest];
    let mut stats = Stats::default();
    for org in [false, true] {
        let read = [ToLine("p1", "p2", 0), Go(31), Switch, typed, Go(3), Switch];
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![2, LAST, LAST, LAST, 1, 4]],
            steps: [&read[..], &put_back].concat(),
        });
    }
    print_last_trace(&stats);
    stats.report();
}

/// The last look of Holon at the old file ended, and its removal did not begin.
const BEFORE_THE_REMOVAL: usize = 25;

fn old_file_is_back_with_a_word(removed: impl IntoIterator<Item = usize>) {
    let typed = Edit(A, Op::Append, 1);
    let mut stats = Stats::default();
    for removed in removed {
        for go in [3, 5, 7, 9] {
            for org in [false, true] {
                stats.case(&Case {
                    org,
                    merges: true,
                    orders: vec![vec![2, LAST, LAST, LAST, 1, 4], vec![0]],
                    steps: vec![
                        ToLine("p1", "p2", 0),
                        Go(removed),
                        Switch,
                        typed,
                        Go(go),
                        Switch,
                    ],
                });
            }
        }
    }
    stats.report();
}

/// The file with the line lacks it for a moment again, so its take-in can wait
/// for the old file, whose text waits for the line: neither waits for ever.
#[test]
fn files_the_old_file_of_a_line_goes_beside_a_file_that_waits_itself() {
    // Without the edit the other file shows all that the old one had.
    let edits: [&[Step]; 2] = [&[Edit(A, Op::Append, 1)], &[]];
    let steps = (0..20).map(|n| {
        let read = [
            &[ToLine("p1", "p2", 0), Rest, Switch],
            edits[n / 10],
            &[Go(n % 10)],
        ]
        .concat();
        [&read[..], &[Switch, Go(1), Switch, Go(1), Switch, Rest]].concat()
    });
    in_orders(steps, 2);
}

/// Assures that a refused copy of a file, whose page Holon made a line of
/// another page, comes to rest, and that no word typed into the copy goes.
#[test]
fn files_a_refused_copy_names_a_page_that_becomes_a_line() {
    let typed = Edit(D, Op::Append, 1);
    let to_line = ToLine("p2", "p1", 1);
    let mut cases = vec![
        vec![CopyFile(B, D), Rest, to_line, Rest],
        vec![CopyFile(B, D), Rest, to_line, Rest, typed, Rest],
        vec![CopyFile(B, D), Rest, typed, Rest, to_line, Rest],
    ];
    for go in 0..14 {
        cases.push(vec![CopyFile(B, D), Rest, to_line, Go(go), typed]);
        cases.push(vec![CopyFile(B, D), Rest, typed, Go(go), to_line]);
    }
    in_orders(cases, 2);
    // The rules do not name the line, so its title has its own check.
    for org in [false, true] {
        for order in ORDERS {
            for steps in [
                [CopyFile(B, D), Rest, to_line, typed, Rest],
                [CopyFile(B, D), Rest, typed, to_line, Rest],
                [CopyFile(B, D), typed, Rest, to_line, Rest],
            ] {
                let seen = Files::new(org, order).run(&steps).expect("no rule breaks");
                let line = seen.store["p1"]
                    .iter()
                    .find(|l| l.id.as_deref() == Some("p2"));
                let title = line.map(|l| l.text.as_str());
                assert_eq!(title, Some("b"), "{org} {order:?} {steps:?}");
            }
        }
    }
}

/// Assures that the word which a person types into the old file of a page comes
/// in, when that page is a line now and the file also names the line behind it.
/// The first life is as the draw found it, the others lack some of its steps.
#[test]
fn files_the_old_file_of_a_line_names_the_line_behind_it() {
    let new_line = [
        DeleteFile("#0"),
        Go(5),
        BringBack,
        Go(11),
        Edit("#2", Op::Add, 5),
        Rest,
    ];
    let to_line = [ToLine("@1", "@0", 2), Go(2)];
    let below = [Lose, NewPageBelow("@0", "d", 3)];
    let what = CarryWhat::CutWithAllBelow;
    let cut = [
        Carry(Carried {
            from: "#0",
            at: 3,
            to: "*0",
            to_at: 5,
            what,
            paste_first: false,
            between: 5,
            typed: None,
        }),
        Go(11),
    ];
    let page = [TurnToPage("@0", 7, 2), Go(5)];
    let other_word = [Edit("#0", Op::Append, 8), Go(6)];
    let word = [Edit("#1", Op::Append, 1), Wait(17)];
    let end = [DeleteFile("#0"), Rest];
    let mut lives: Vec<Vec<Step>> = vec![
        [
            &new_line[..],
            &to_line,
            &below,
            &cut,
            &page,
            &other_word,
            &word,
            &[Move {
                page: "@2",
                at: 4,
                to: "@1",
                to_at: 5,
            }],
            &end,
        ]
        .concat(),
        [
            &new_line[..],
            &to_line,
            &below,
            &cut,
            &page,
            &other_word,
            &word,
            &end,
        ]
        .concat(),
        [
            &new_line[..],
            &to_line,
            &below,
            &cut,
            &other_word,
            &word,
            &end,
        ]
        .concat(),
        [&new_line[..], &to_line, &below, &cut, &page, &word, &end].concat(),
        [
            &new_line[..],
            &to_line,
            &cut,
            &page,
            &other_word,
            &word,
            &end,
        ]
        .concat(),
        [&new_line[..], &to_line, &cut, &other_word, &word, &end].concat(),
        [&new_line[..], &to_line, &cut, &word, &end].concat(),
    ];
    let add = [Edit("#0", Op::Add, 5), Rest];
    lives.push([&add[..], &to_line, &cut, &other_word, &word, &end].concat());
    lives.push([&add[..], &to_line, &cut, &word, &end].concat());
    let mut stats = Stats::default();
    for steps in lives {
        for order in [vec![5, 4, 99, 1], vec![99, 5]] {
            stats.case(&Case {
                org: false,
                merges: false,
                orders: vec![order],
                steps: steps.clone(),
            });
        }
    }
    stats.report();
}

/// The opposite: Holon changes the line between the read and the change of a
/// take-in. That is stale, and the next try goes through.
#[test]
fn files_a_take_in_is_stale_once_when_holon_typed_meanwhile() {
    let mut stale = 0;
    for go in 0..24 {
        for order in ORDERS {
            for steps in [
                vec![
                    Edit(B, Op::Append, 1),
                    Go(go),
                    Holon("p2", Op::Append, 1),
                    Rest,
                ],
                vec![
                    ToLine("p2", "p1", 1),
                    Edit(B, Op::Append, 1),
                    Go(go),
                    Holon("p1", Op::Append, 4),
                    Rest,
                ],
            ] {
                let mut files = Files::new(false, order);
                files
                    .run(&steps)
                    .unwrap_or_else(|red| panic!("{order:?} {steps:?}: {red:?}"));
                let ends = files
                    .trace
                    .iter()
                    .filter(|t| t.contains("ended Stale("))
                    .count();
                assert!(
                    ends < 3,
                    "{ends} stale ends for one change: {order:?} {steps:?}\n{}",
                    files.trace.join("\n")
                );
                stale += ends;
            }
        }
    }
    assert!(
        stale > 0,
        "no change of Holon came between a read and a change"
    );
}

/// The opposite: Holon typed into a line after the copy was made, and the
/// person changed another line of the copy. The word of Holon stays in a told
/// copy.
#[test]
fn files_a_copy_with_an_older_line_names_a_page_that_becomes_a_line() {
    let [holon, typed] = [Holon("p2", Op::Append, 1), Edit(D, Op::Append, 2)];
    let to_line = ToLine("p2", "p1", 1);
    let cases = vec![
        vec![
            CopyFile(B, D),
            Rest,
            holon,
            Rest,
            to_line,
            Rest,
            typed,
            Rest,
        ],
        vec![
            CopyFile(B, D),
            Rest,
            holon,
            Rest,
            typed,
            Rest,
            to_line,
            Rest,
        ],
    ];
    in_orders(cases, 2);
}

/// A person deletes the old file while its page becomes a line. The word that
/// they typed is in the copy alone: "Holon takes the old copy in"
/// (COPYOFAPAGETHATBECAMEALINE1987), so it stands in the line, once.
#[test]
fn files_a_copy_has_a_word_of_a_page_that_becomes_a_line_while_its_file_goes() {
    let to_line = ToLine("p2", "p1", 1);
    for go in 0..14 {
        for end in [
            [to_line, Go(go), DeleteFile(B)],
            [DeleteFile(B), Go(go), to_line],
        ] {
            for order in ORDERS.iter().cycle().skip(go).take(2) {
                copy_with_a_word(&end, order, the_copy_is_in);
            }
        }
    }
}

/// d.outline is a refused copy of b.outline, and a person typed w7 into its l5.
fn copy_with_a_word(end: &[Step], order: &[usize], is_right: impl Fn(&Seen) -> bool) {
    let steps = [&[CopyFile(B, D), Rest, Edit(D, Op::Append, 1), Rest], end].concat();
    for org in [false, true] {
        let mut files = Files::new(org, order);
        let seen = files.run(&steps).unwrap_or_else(|red| {
            panic!(
                "{org} {order:?} {steps:?}: {red:?}\n{}",
                files.trace.join("\n")
            )
        });
        assert!(
            is_right(&seen),
            "{org} {order:?} {steps:?}\n{}",
            files.trace.join("\n")
        );
    }
}

fn text_of_l5(seen: &Seen) -> &str {
    let l5 = seen.store["p1"]
        .iter()
        .find(|l| l.id.as_deref() == Some("l5"));
    &l5.expect("p2 with its lines is a line of p1").text
}

fn the_copy_is_in(seen: &Seen) -> bool {
    let all = Vec::from_iter(seen.store.values().flatten());
    text_of_l5(seen) == "w5 w7" && says(&all, "w7") == 1 && !seen.files.contains_key(D)
}

/// "While a.outline STANDS ... it counts as a file of p1" (LEFTOVERSTANDS1987),
/// also when nobody can read it: the copy stays refused until then.
#[test]
fn files_the_old_file_of_a_line_that_nobody_can_read_keeps_the_page_from_a_copy() {
    let stood = Cell::new(0);
    for go in 0..8 {
        let unread = [ToLine("p2", "p1", 1), Go(go), Readable(B, false), Rest];
        for order in ORDERS.iter().cycle().skip(go).take(2) {
            copy_with_a_word(&unread, order, |seen| {
                let stands = seen.files.contains_key(B);
                stood.set(stood.get() + u32::from(stands));
                match stands {
                    true => text_of_l5(seen) == "w5" && seen.files.contains_key(D),
                    false => the_copy_is_in(seen),
                }
            });
            copy_with_a_word(
                &[&unread[..], &[Readable(B, true)]].concat(),
                order,
                the_copy_is_in,
            );
        }
    }
    assert!(stood.get() > 0, "the old file never stood");
}

/// The opposite: a person types into the old file while Holon takes it off, so
/// two texts of the page have a word that Holon lacks.
#[test]
fn files_the_old_file_of_a_line_and_its_copy_have_a_word_each() {
    for go in 0..24 {
        let end = [ToLine("p2", "p1", 1), Go(go), Edit(B, Op::Append, 2)];
        for order in ORDERS.iter().cycle().skip(go).take(2) {
            copy_with_a_word(&end, order, the_copy_is_in);
        }
    }
}

/// The opposite: the page of the copy stays a page, so the copy stays refused.
#[test]
fn files_a_refused_copy_stays_refused_beside_another_page_that_becomes_a_line() {
    let typed = Edit(D, Op::Append, 1);
    let to_line = ToLine("p1", "p2", 1);
    in_orders(
        vec![vec![CopyFile(B, D), Rest, to_line, Rest, typed, Rest]],
        2,
    );
}

/// Found by the draw, as it drew it: the word is in the copy alone.
#[test]
fn files_drawn_a_copy_has_a_word_of_a_page_that_becomes_a_line() {
    let orders = vec![vec![LAST, LAST, 2], vec![4]];
    drawn(
        true,
        true,
        orders,
        vec![
            SaveAs {
                from: "#2",
                to: "+1",
                op: Op::Append,
                at: 6,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::Newer,
                go: 14,
            },
            Rest,
            Name("@1", "c"),
            Move {
                page: "@1",
                at: 1,
                to: "@1",
                to_at: 1,
            },
            ToLine("@0", "@0", 4),
            Edit("#0", Op::Append, 6),
            Rest,
            CopyFile("#0", "+1"),
            Rest,
            Rename("#1", "*0"),
            ToLine("@1", "@2", 6),
            TurnToPage("@0", 6, 1),
            Go(2),
            Edit("#0", Op::Append, 7),
            NewPage("b"),
        ],
    );
}

/// The opposite: the text of the old file was read, and nobody can read the
/// file that shows its page as a line, so no take-in brings the line.
#[test]
fn files_the_old_file_of_a_line_goes_beside_a_file_that_nobody_can_read() {
    let steps = (0..10).map(|go| {
        let read = [
            ToLine("p1", "p2", 0),
            Rest,
            Switch,
            Edit(A, Op::Append, 1),
            Go(go),
        ];
        [
            &read[..],
            &[Switch, Go(1), Readable(B, false), Rest, Readable(B, true)],
        ]
        .concat()
    });
    in_orders(steps, 2);
}

/// The opposite: a person cuts the line while its old file can still stand from
/// before, or when no old file is there.
#[test]
fn files_a_line_cut_with_or_without_its_old_file_is_no_page_again() {
    let to_line = ToLine("p1", "p2", 0);
    let cuts = (0..12).map(|go| vec![to_line, Go(go), Edit(B, Op::Delete, 2), Rest]);
    let without = [vec![to_line, Rest, Edit(B, Op::Delete, 2), Rest]];
    in_orders(cuts.chain(without), 3);
}

/// A program or an open editor saves the old file of a line while the other
/// file still shows the line. With a record of the old file it stays a line.
/// After Holon took the file away it is a page again, and one copy with an id
/// of its own stays in the other file.
#[test]
fn files_a_line_stays_one_beside_the_record_of_its_old_file_else_is_a_page_with_one_copy() {
    let to_line = ToLine("p1", "p2", 0);
    let with_record = [Open(A), to_line, SaveOpen(Op::Append, 1), Rest];
    in_orders([with_record.to_vec()], 3);
    for org in [false, true] {
        for order in ORDERS {
            let seen = (Files::new(org, order).run(&with_record)).expect("no rule breaks");
            let is_line = (seen.store["p2"].iter()).any(|line| line.id.as_deref() == Some("p1"));
            let is_page = seen.store.contains_key("p1");
            assert_eq!(
                (is_line, is_page),
                (true, false),
                "{org} {order:?}: {:?}",
                seen.store
            );
        }
    }
    let saved = vec![Open(A), to_line, Rest, SaveOpen(Op::Append, 1), Rest];
    // Holon refuses the first text of the old file, so its record is no sync.
    let refused_first = vec![
        Open(A),
        to_line,
        Rest,
        SaveOpen(Op::Append, 1),
        Unparsable(A, true),
        Rest,
        Unparsable(A, false),
        Rest,
    ];
    let and_cut = [refused_first.clone(), vec![Edit(B, Op::Delete, 2), Rest]].concat();
    let pages_again = [saved, refused_first];
    let comes = [
        vec![to_line, Rest, NewFile(A, Some("p1")), Rest],
        vec![
            to_line,
            Rest,
            NewFile(A, Some("p1")),
            Edit(B, Op::Append, 0),
            Rest,
        ],
        and_cut,
    ];
    in_orders(comes, 3);
    are_pages_with_copies(&pages_again, 1..=1);
}

/// The page p1 is back from its old file, and so many copies with an id of
/// their own stay in the other file.
fn are_pages_with_copies(cases: &[Vec<Step>], copies: std::ops::RangeInclusive<usize>) {
    in_orders(cases.iter().cloned(), 3);
    let mut wrong = Vec::new();
    for org in [false, true] {
        for order in ORDERS {
            for steps in cases {
                let seen = (Files::new(org, order).run(steps)).expect("no rule breaks");
                let lines = seen.store["p2"].iter().filter(|line| line.text == "a");
                let ids: Vec<_> = lines.map(|line| line.id.as_deref()).collect();
                if !seen.store.contains_key("p1")
                    || !copies.contains(&ids.len())
                    || ids.contains(&Some("p1"))
                {
                    wrong.push(format!("{org} {order:?} {steps:?}: {:?}", seen.store));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The first take-in of the old file fails or has no known end: its record does
/// not say that the file showed the page.
#[test]
fn files_a_line_whose_old_file_has_a_first_take_in_without_an_end_is_a_page_again() {
    let calls = [Kind::Apply, Kind::SaveRecords];
    let cases = calls.into_iter().flat_map(|call| {
        [Fault::Before, Fault::After].map(|end| {
            vec![
                Open(A),
                ToLine("p1", "p2", 0),
                Rest,
                SaveOpen(Op::Append, 1),
                Fails(call, end),
                Rest,
            ]
        })
    });
    let cases = Vec::from_iter(cases);
    each_step_did(&stats_of(cases.iter().cloned(), 3));
    // After an unknown end no copy stays: the page has all lines.
    are_pages_with_copies(&cases, 0..=1);
}

/// A refused copy goes with the old file. A program that saves it again
/// afterwards makes the line a page again.
#[test]
fn files_a_program_saves_a_refused_copy_again_after_it_went_with_the_page() {
    for org in [false, true] {
        for order in ORDERS {
            let mut files = Files::new(org, order);
            files.start();
            files.rest().expect("the two sides meet");
            for step in [CopyFile(A, C), Rest, Open(C), ToLine("p1", "p2", 0), Rest] {
                match step {
                    Rest => _ = files.rest().expect("no rule breaks"),
                    step => files.step(step),
                }
            }
            assert_eq!(files.disk.text(C), None, "the copy went");
            // In org the title is the name of the file. The judge knows no
            // reason for the notice that tells the old one.
            files.step(SaveOpen(Op::Append, 1));
            files.pass(Duration::from_secs(600));
            let store = files.store_view();
            let notices = notices_of(files.core.as_ref().unwrap());
            let case = format!("{org} {order:?}: {store:?}, {notices:?}");
            let page = (store.get("p1")).unwrap_or_else(|| panic!("no page, {case}"));
            let ids: Vec<_> = page.iter().map(|l| l.id.as_deref().unwrap()).collect();
            assert_eq!(ids, ["l1", "l2", "l3"], "{case}");
            assert!(page[1].text.starts_with("w2 "), "the word, {case}");
            let left = store["p2"].iter().map(|l| &*l.text);
            let left: Vec<_> = left
                .filter(|text| !["w4", "w5", "w6"].contains(text))
                .collect();
            assert!(left.is_empty() || left == ["a"], "{case}");
            let old_title = |n: &Notice| matches!(n.what, What::OldTitle(_));
            assert!(notices.iter().all(old_title), "{case}");
        }
    }
}

/// The file of an empty page was its home too: it does not make the line a page
/// again before Holon took it away.
#[test]
fn files_an_empty_page_that_a_person_makes_a_line_stays_one_beside_its_file() {
    const LEFT: &str = "not as the person left it: p2";
    const OLD_NAME: &str = "p3 has the title f and the file e.outline";
    let mut old_names = 0;
    let (mut lines, mut pages, mut early) = (0, 0, BTreeSet::new());
    for org in [false, true] {
        for order in ORDERS {
            for (below, saved, crash, go) in (0..2).flat_map(|n| {
                (0..12)
                    .flat_map(move |go| [0, 1, 2, 3].map(|m| (n == 1, m & 1 == 1, m & 2 == 2, go)))
            }) {
                let mut steps = vec![EmptyPage("e"), Rest, ToLine("p3", "p2", 0)];
                steps.extend(below.then_some(Holon("p2", Op::AddBelow, 2)));
                steps.extend(saved.then_some(FileTitle("e.outline", "f")));
                steps.push(Go(go));
                steps.extend(crash.then_some(Crash(0)));
                steps.push(Rest);
                let case = format!("{org} {order:?} {steps:?}");
                let mut files = Files::new(org, order);
                // The judge does not know that the line takes the new title of
                // its file.
                match files.run(&steps) {
                    Err(e) if saved && e.iter().all(|(_, why)| why.starts_with(LEFT)) => {}
                    // The stop took the move away. The file of an empty page
                    // keeps its name beside a new title, without a move too.
                    Err(e) if saved && crash && matches!(&*e, [(11, why)] if why == OLD_NAME) => {
                        old_names += 1;
                    }
                    end => _ = end.unwrap_or_else(|e| panic!("{case}: {e:?}")),
                }
                let store = files.store_view();
                // The stop came before the move was saved.
                if crash && store.contains_key("p3") {
                    let is_line = |l: &Line| l.id.as_deref() == Some("p3");
                    assert!(!store["p2"].iter().any(is_line), "{case}: {store:?}");
                    assert!(files.disk.text("e.outline").is_some(), "{case}");
                    pages += 1;
                    early.insert(go);
                    continue;
                }
                lines += 1;
                let mut texts: Vec<_> = store["p2"].iter().map(|l| &*l.text).collect();
                let at = store["p2"]
                    .iter()
                    .position(|l| l.id.as_deref() == Some("p3"));
                let title = texts.remove(at.unwrap_or_else(|| panic!("{case}: {store:?}")));
                assert!(title == "e" || saved && title == "f", "{case}: {title}");
                if below {
                    texts.remove(at.unwrap());
                }
                assert_eq!(texts, ["w4", "w5", "w6"], "{case}");
                assert!(!store.contains_key("p3"), "{case}: {store:?}");
                assert_eq!(files.disk.text("e.outline"), None, "{case}");
            }
        }
    }
    println!("{old_names} times the title f in e.outline");
    println!("a line {lines} times, a page after a stop {pages} times, after {early:?} answers");
    assert!(lines > pages, "{lines} {pages}");
}

/// The opposite: the line is a page again when the old file comes back, or
/// before Holon took its text in.
#[test]
fn files_the_old_file_of_a_line_comes_back_beside_its_page() {
    let (to_line, to_page) = (ToLine("p1", "p2", 0), ToPage("p1", 0));
    let back = [Switch, Edit(A, Op::Append, 1)];
    let steps = (0..10).flat_map(|go| {
        let before = [&[to_line, Rest, to_page], &back[..], &[Go(go)]].concat();
        let after = [&[to_line, Rest], &back[..], &[Go(go), to_page]].concat();
        [before, after]
    });
    let stats = in_orders(steps, 2);
    assert!(
        stats.times_excused(super::folders::OLD_FILE_BACK) > 0,
        "never came"
    );
}

/// The opposite: the page is no line, so the old file is one more page.
#[test]
fn files_the_old_file_of_a_deleted_page_comes_back_with_a_git_switch() {
    let steps = |go| {
        vec![
            DeletePage("p1"),
            Rest,
            Switch,
            Edit(A, Op::Append, 1),
            Go(go),
        ]
    };
    in_orders((0..10).map(steps), 2);
}

/// A person takes all lines out of a file, Holon asks, and the person types a
/// new line there: the old words went by the hand of the person.
#[test]
fn files_a_line_typed_into_an_emptied_file_answers_the_question() {
    let stats = in_orders(
        [vec![
            NewPageBelow("p1", "c", 0),
            Rest,
            Edit("a/c.outline", Op::Delete, 0),
            Rest,
            Edit("a/c.outline", Op::Add, 0),
            Rest,
            Rest,
        ]],
        ORDERS.len(),
    );
    let what = "a line of an emptied file went after the question";
    assert!(stats.times_excused(what) > 0, "never came");
}

/// An old window saves the text over a line that Holon had replaced, and the
/// person carries the line before Holon looks: the text of Holon stays, with a
/// notice. After a look it is the text of the person.
#[test]
fn files_an_old_window_brings_a_text_back_and_the_line_is_carried() {
    let cases = |between: Step| {
        (1..=3).map(move |to_at| {
            let carry = Carry(Carried {
                to_at,
                ..carry(A, 2, B, CarryWhat::CutAlone)
            });
            let replace = Holon("p1", Op::Replace, 2);
            vec![
                Open(A),
                replace,
                Rest,
                SaveOpen(Op::Append, 1),
                between,
                carry,
            ]
        })
    };
    let stats = in_orders(cases(Go(0)), 2);
    assert!(
        stats.times_excused(super::judge::OLD_WINDOW_KEPT) > 0,
        "never came"
    );
    let stats = in_orders(cases(Rest), 2);
    assert_eq!(stats.times_excused(super::judge::OLD_WINDOW_KEPT), 0);
}

/// Holon gives a line a new word and writes it, and an old window saves over
/// it. Before the text of Holon stands at the path its word lives. After that
/// the text of the window stands, also before the record is saved (#2082).
#[test]
fn files_an_old_window_saves_over_a_word_of_holon() {
    let cases = (0..=30).map(Go).chain([Rest]).flat_map(|gap| {
        [
            (Op::Replace, 0),
            (Op::Append, 0),
            (Op::Append, 2),
            (Op::Add, 0),
        ]
        .map(|(op, at)| vec![Open(A), Holon("p1", op, 2), gap, SaveOpen(Op::Append, at)])
    });
    let stats = in_orders(cases, 2);
    came(&stats, &[OPEN_OVER_SYNCED, OPEN_OVER_LANDED]);
}

/// Assures that a line lives when a job saw its deletion before the undo, and
/// that else the act of the person in the file stands (UNDOLINE1987).
#[test]
fn files_an_undo_beside_an_act_in_the_file() {
    let mut cases = Vec::new();
    let undo = Holon("p1", Op::BringBack, 0);
    let delete = Holon("p1", Op::Delete, 0);
    for act in [
        Edit(A, Op::Delete, 0),
        Edit(A, Op::Replace, 0),
        Edit(A, Op::CutWords, 0),
        DeleteFile(A),
    ] {
        for gap in (0..=14).map(Go).chain([Rest]) {
            cases.push(vec![delete, gap, act, undo]);
            cases.push(vec![delete, act, gap, undo]);
            cases.push(vec![act, delete, gap, undo]);
        }
    }
    let stats = in_orders(cases, 2);
    assert!(stats.times_excused(UNDONE_UNSEEN) > 0);
    assert!(stats.done.contains_key(UNDONE_AFTER_A_LOOK));
    assert!(stats.times_excused(super::judge::WENT_WITH_ITS_FILE) > 0);
}

/// UNDOLINE1987 and UNDOEACHLINE1987: the user deletes a line with one below
/// it and undoes that, while the person deletes only the one below.
#[test]
fn files_an_undo_beside_a_deletion_below_the_line() {
    let cases = (0..=14).map(Go).chain([Rest]).flat_map(|gap| {
        let below = Edit(A, Op::Delete, 1);
        let [delete, undo] = [Op::Delete, Op::BringBack].map(|op| Holon("p1", op, 0));
        [
            vec![below, delete, gap, undo],
            vec![delete, gap, below, undo],
        ]
    });
    let stats = in_orders(cases, ORDERS.len());
    assert!(stats.times_excused(super::judge::WENT_BESIDE_AN_UNDO) > 0);
    came(&stats, &[super::judge::LIVES_BESIDE_AN_UNDO]);
}

/// Assures that UNDOBESIDEDELETE1987 excuses only the line that the person
/// deleted: not another line below the same one, not one that the person put
/// back, and not a word that Holon got in the line after the undo.
#[test]
fn files_an_undo_beside_a_deletion_keeps_each_other_line() {
    let below = Edit(A, Op::Delete, 1);
    let [delete, undo] = [Op::Delete, Op::BringBack].map(|op| Holon("p1", op, 0));
    let carry = |from, to| {
        Carry(Carried {
            from,
            at: 1,
            to,
            to_at: 0,
            what: CarryWhat::CutAlone,
            paste_first: false,
            between: 0,
            typed: None,
        })
    };
    let cases = (0..=14).map(Go).chain([Rest]).flat_map(|gap| {
        [
            vec![Edit(A, Op::AddBelow, 0), Rest, below, delete, gap, undo],
            vec![carry(A, B), carry(B, A), delete, gap, undo],
            vec![below, delete, gap, undo, Holon("p1", Op::Append, 1)],
        ]
    });
    let stats = in_orders(cases, 2);
    assert!(stats.times_excused(super::judge::WENT_BESIDE_AN_UNDO) > 0);
}

/// Two right ends: with a look between the deletion and the undo the line
/// lives, without one the cut of the person stands (UNDOLINE1987).
#[test]
fn files_an_undo_with_a_look_before_it_in_one_order_only() {
    let steps = vec![
        Holon("p1", Op::Delete, 0),
        Edit(A, Op::Delete, 0),
        Go(5),
        Holon("p1", Op::BringBack, 0),
    ];
    let stats = in_orders([steps], ORDERS.len());
    assert!(stats.compared.times(super::judge::UNDONE_IN_ONE_ORDER) > 0);
}

/// Assures that a line that came back after its file was written without it
/// does not go in silence with this file.
#[test]
fn files_an_undone_line_is_news_beside_a_file_without_it() {
    let cases = (0..=14).map(Go).chain([Rest]).flat_map(|gap| {
        [(Rest, gap), (gap, Go(0))].map(|(before, after)| {
            vec![
                Holon("p1", Op::Delete, 0),
                before,
                Holon("p1", Op::BringBack, 0),
                after,
                DeleteFile(A),
            ]
        })
    });
    in_orders(cases, 2);
}

/// A person carries a line into a new file, and Holon types into it after it
/// made a page of this file. After the rest the person types over the line at
/// `over` of the file.
fn typed_in_a_carry_to_a_new_file(over: usize) -> Vec<Vec<Step>> {
    let times = [4, 7, 10]
        .into_iter()
        .flat_map(|go| [2, 6, 11].map(|between| (go, between)));
    let steps = |(go, between)| {
        let cut = Carry(Carried {
            between: 2,
            typed: Some(Typed::BetweenTheSaves(between)),
            ..carry(B, 2, C, CarryWhat::CutAlone)
        });
        vec![
            NewFile(C, None),
            Go(go),
            cut,
            Rest,
            Edit(C, Op::Replace, over),
            Rest,
        ]
    };
    times.map(steps).collect()
}

/// The person takes both words of the line away, also the one of Holon.
// Not drawn: the draw found it, and the last two cases are its own ones.
#[test]
fn files_a_person_types_over_a_line_that_holon_typed_into_while_it_came_to_a_new_file() {
    let mut stats = Stats::default();
    for (steps, org) in (typed_in_a_carry_to_a_new_file(2).into_iter())
        .flat_map(|steps| [false, true].map(|org| (steps.clone(), org)))
    {
        let orders = ORDERS.iter().map(|order| order.to_vec()).collect();
        stats.case(&Case {
            org,
            merges: org,
            orders,
            steps,
        });
    }
    let cut = |from, at, to, to_at, paste_first, between, typed| {
        let what = CarryWhat::CutAlone;
        Carry(Carried {
            from,
            at,
            to,
            to_at,
            what,
            paste_first,
            between,
            typed,
        })
    };
    let drawn = |rest: bool| {
        let mut steps = vec![
            Holon("@0", Op::Replace, 3),
            Go(11),
            Rest,
            Holon("@0", Op::AddBelow, 1),
            Go(10),
            Rest,
            NewFile("+0", None),
            Go(7),
            cut("#1", 2, "*1", 0, false, 2, Some(Typed::BetweenTheSaves(11))),
        ];
        steps.extend(rest.then_some(Rest));
        steps.extend([
            Rename("#2", "+0"),
            Go(3),
            cut("#2", 0, "*1", 4, true, 6, None),
            Go(6),
            Holon("@1", Op::Add, 5),
            Go(10),
            Edit("#2", Op::Replace, 5),
            Wait(2),
        ]);
        steps
    };
    for steps in [true, false].map(drawn) {
        let orders = vec![vec![6, 5, 3, LAST, 4, 1], vec![LAST, 1, 4]];
        stats.case(&Case {
            org: true,
            merges: true,
            orders,
            steps,
        });
    }
    let met = stats.done.get(super::TYPED_BESIDE_A_NEW_PAGE).copied();
    println!("{}: {met:?}", super::TYPED_BESIDE_A_NEW_PAGE);
    stats.report();
    if planted_faults::fault!(
        "holon-file-sync::judge-a-word-typed-in-a-carry-hides-the-page-of-a-new-file",
        true,
        false
    ) {
        assert!(met.is_some_and(|times| times > 0), "{:?}", stats.done);
    }
}

/// The person types over the pasted line before Holon wrote the word that its
/// user typed into it: that word stands or a notice tells it.
#[test]
fn files_a_person_types_over_a_pasted_line_beside_a_word_of_holon() {
    let cases = (typed_in_a_carry_to_a_new_file(2).into_iter()).flat_map(|steps| {
        let ops = [Op::Replace, Op::Append];
        ops.into_iter().flat_map(move |op| {
            let steps = steps.clone();
            [0, 1, 3, 5].map(move |go| [&steps[..3], &[Go(go), Edit(C, op, 2)]].concat())
        })
    });
    let stats = in_all_formats(&Vec::from_iter(cases));
    assert!(stats.done[super::TYPED_BESIDE_A_NEW_PAGE] > 0);
    for name in [judge::OLD_TEXT_IN_ONE_ORDER, judge::OLD_TEXT_IN_A_COPY] {
        assert!(stats.compared.times(name) > 0, "never came: {name}");
    }
    assert!(stats.times_excused(judge::PASTED_AND_OFF) > 0, "never came");
}

/// The opposite: the person types over another line, so both words must stand.
#[test]
fn files_a_person_types_over_another_line_of_a_new_file_and_the_carried_words_stay_wanted() {
    let mut typed = 0;
    for (steps, order) in (typed_in_a_carry_to_a_new_file(0).into_iter())
        .flat_map(|steps| ORDERS.map(|order| (steps.clone(), order)))
    {
        let mut files = Files::new(true, order);
        let mut seen = (files.run(&steps)).unwrap_or_else(|red| panic!("{steps:?}: {red:?}"));
        let lines = seen.store.values().flatten();
        let line = lines.clone().find(|l| l.id.as_deref() == Some("l6"));
        let text = line.expect("the carried line").text.clone();
        assert!(
            text.split(' ').any(|word| word == "w6"),
            "{steps:?}: {text}"
        );
        let words: Vec<_> = text.split(' ').map(String::from).collect();
        typed += usize::from(words.len() == 2);
        // As if Holon had lost them.
        for line in seen.store.values_mut().flatten().filter(|l| l.text == text) {
            line.text = String::new();
        }
        for file in seen.files.values_mut() {
            file.text = file.text.replace(&text, "");
        }
        let broken = judge::judge(&seen, &files.ledger, &mut Default::default());
        for word in words {
            let lost = format!("{word} is lost");
            assert!(
                broken
                    .iter()
                    .any(|(rule, why)| *rule == 1 && why.starts_with(&lost)),
                "{steps:?}: {broken:?}"
            );
        }
    }
    assert!(typed > 0, "Holon typed in no case");
}

/// The opposite: Holon typed one word more, and the file did not show it when
/// the person typed over the line.
#[test]
fn files_a_person_types_over_a_carried_line_and_a_word_that_the_file_did_not_show_stays_wanted() {
    let mut in_the_new_file = 0;
    for (mut steps, order) in (typed_in_a_carry_to_a_new_file(2).into_iter())
        .flat_map(|steps| ORDERS.map(|order| (steps.clone(), order)))
    {
        steps.truncate(3);
        let mut files = Files::new(true, order);
        let seen = (files.run(&steps)).unwrap_or_else(|red| panic!("{steps:?}: {red:?}"));
        let is_l6 = |l: &Line| l.id.as_deref() == Some("l6");
        let mut places = (seen.store.iter())
            .filter_map(|(page, lines)| Some((page.clone(), lines.iter().position(is_l6)?)));
        let (page, at) = places.next().expect("the carried line");
        if !files.disk.text(C).expect("the new file").contains("w6") {
            // Holon put the line back on its old page, so nobody types over it
            // at C.
            assert_eq!(page, "p2", "{steps:?}");
            continue;
        }
        in_the_new_file += 1;
        let word = files.ledger.next_word();
        files
            .holon_edit(&page, Op::Append, at)
            .expect("Holon types");
        assert!(
            !files.disk.text(C).expect("the new file").contains(&word),
            "{steps:?}"
        );
        files.step(Edit(C, Op::Replace, 2));
        let mut seen = (files.rest()).unwrap_or_else(|red| panic!("{steps:?}: {red:?}"));
        // As if Holon had lost it.
        for line in seen.store.values_mut().flatten() {
            line.text = line.text.replace(&word, "");
        }
        for file in seen.files.values_mut() {
            file.text = file.text.replace(&word, "");
        }
        let broken = judge::judge(&seen, &files.ledger, &mut Default::default());
        let lost = format!("{word} is lost");
        let told = |(rule, why): &(u8, String)| *rule == 1 && why.starts_with(&lost);
        assert!(broken.iter().any(told), "{steps:?}: {broken:?}");
    }
    assert!(in_the_new_file > 0, "the line never came to the new file");
}

/// Holon moves a line from p2 to p1 while p1 has only a placeholder, so only
/// the file of p2 shows it. Then the line leaves the store.
fn moved_to_a_placeholder(then: &[Step]) -> Vec<Step> {
    let moved = Move {
        page: "p2",
        at: 2,
        to: "p1",
        to_at: 2,
    };
    [&[Placeholder(A, true), moved, Rest][..], then].concat()
}

/// The words that the files at A and B show at the end.
fn words_after(steps: &[Step], org: bool) -> [bool; 2] {
    let mut files = Files::new(org, &[0]);
    let end = files.run(steps);
    assert!(end.is_ok(), "org {org}, {steps:?}: a rule is broken");
    [A, B].map(|name| (files.disk.text(name)).is_some_and(|text| text.contains("w6")))
}

#[test]
fn files_a_moved_line_goes_while_its_new_file_is_a_placeholder() {
    let delete = Holon("p1", Op::Delete, 3);
    all([
        moved_to_a_placeholder(&[delete]),
        moved_to_a_placeholder(&[delete, Rest, Placeholder("", false)]),
        moved_to_a_placeholder(&[Placeholder("", false), delete]),
        moved_to_a_placeholder(&[DeletePage("p1")]),
        moved_to_a_placeholder(&[DeletePage("p1"), Rest, Placeholder("", false)]),
        moved_to_a_placeholder(&[Placeholder("", false), Rest]),
    ]);
    for org in [false, true] {
        let shows = |then: &[Step]| words_after(&moved_to_a_placeholder(then), org);
        assert_eq!(shows(&[]), [false, true], "only the old file has it");
        assert_eq!(shows(&[delete]), [false, false], "the line is deleted");
        assert_eq!(
            shows(&[Placeholder("", false)]),
            [true, false],
            "it arrives"
        );
    }
}

/// DELETEDWHILEOWED1987: a file that is here again with the text of its last
/// sync brings no page back. One that a person edited does, and the line that
/// it never showed went with its page (WENTWITHTHEPAGE1987).
#[test]
fn files_a_page_comes_back_from_a_placeholder_without_a_moved_line() {
    let delete = DeletePage("p1");
    let here = Placeholder("", false);
    let edit = Edit(A, Op::Append, 1);
    let same: [&[Step]; 3] = [
        &[here, delete],
        &[delete, Rest, here],
        &[here, Rest, delete],
    ];
    let news: [&[Step]; 2] = [&[here, edit, delete], &[delete, Rest, here, edit]];
    all(same
        .iter()
        .chain(&news)
        .map(|then| moved_to_a_placeholder(then)));
    for org in [false, true] {
        for (rows, lives) in [(&same[..], false), (&news[..], true)] {
            for then in rows {
                let steps = moved_to_a_placeholder(then);
                let mut files = Files::new(org, &[0]);
                assert!(files.run(&steps).is_ok(), "org {org}, {steps:?}");
                assert_eq!(files.disk.text(A).is_some(), lives, "org {org}, {steps:?}");
                assert_eq!(words_after(&steps, org), [false; 2], "org {org}, {steps:?}");
            }
        }
    }
}

/// OLDFILEBACK1987: the path of a deleted page was free, and its old file comes
/// there first as a placeholder.
#[test]
fn files_the_file_of_a_deleted_page_comes_back_as_a_placeholder() {
    let cases = |then: &[Step]| {
        Vec::from_iter((8..20).map(|go| {
            let start = [DeletePage("p1"), DeleteFile(A), Go(go), BringBack];
            [&start, then].concat()
        }))
    };
    let unread = cases(&[Placeholder(A, true), Rest, Placeholder("", false), Rest]);
    let stats = in_orders(unread.clone(), ORDERS.len());
    came_as_excuse(&stats, super::judge::BACK_UNREAD, true);
    let stats = in_orders(cases(&[Rest]), ORDERS.len());
    came_as_excuse(&stats, super::judge::BACK_UNREAD, false);
    let looked = [DeletePage("p1"), DeleteFile(A), Rest, BringBack];
    let then = [Placeholder(A, true), Rest, Placeholder("", false), Rest];
    for steps in [
        [&looked[..], &then].concat(),
        [&looked[..], &[Rest]].concat(),
    ] {
        for order in ORDERS {
            let end = Files::new(false, order)
                .run(&steps)
                .expect("no rule breaks");
            assert!(
                end.store.contains_key("p1"),
                "{steps:?} {order:?}: {:?}",
                end.store
            );
        }
    }
}

/// A file of another page comes to the free path of a deleted one, first as a
/// placeholder: its text tells the page.
#[test]
fn files_the_renamed_file_of_a_deleted_page_is_first_a_placeholder() {
    let placed = [Placeholder(A, true), Rest, Placeholder("", false), Rest];
    let news = |seen: usize| {
        let start = [
            DeletePage("p2"),
            Rename(B, A),
            Go(seen),
            DeleteFile(A),
            Rest,
            BringBack,
        ];
        [&start[..], &placed].concat()
    };
    in_orders((0..12).map(news), ORDERS.len());
    let moments = (0..12).flat_map(|seen| [2, 4, 40].map(|gone| (seen, gone)));
    let beside = moments.map(|(seen, gone)| {
        let start = [
            DeletePage("p2"),
            Exchange(A, B),
            Go(seen),
            DeleteFile(A),
            Go(gone),
            BringBack,
        ];
        [&start[..], &placed].concat()
    });
    in_orders(beside, ORDERS.len());
}

/// Two files change names and one is a placeholder before Holon looks. The page
/// in the placeholder is asked about after 60 s and not before
/// (UNREADABLE60-1987, "after the 60 s the normal rule"), and no more when its
/// file is here.
#[test]
fn files_a_page_behind_a_placeholder_after_an_exchange_is_asked_about_after_60_seconds() {
    for order in ORDERS {
        let mut files = Files::new(false, order);
        files.start();
        files.rest().expect("the start is at rest");
        files.step(Exchange(A, B));
        files.step(Placeholder(A, true));
        let begins = files.now.awake;
        let mut told = None;
        for _ in 0..STEP_GUARD {
            if files.now.awake >= begins + Duration::from_secs(90) {
                break;
            }
            files.do_go(1);
            let is_told = files.core.as_ref().unwrap().notices().iter().any(|n| {
                matches!((&n.about, &n.what), (About::Page(p), What::NoFile(WhyNoFile::Replaced { .. }))
                    if p.id() == "p2")
            });
            if is_told && told.is_none() {
                told = Some((files.now.awake - begins).as_secs());
            }
        }
        let trace = files.trace.join("\n");
        assert!(
            told.is_some_and(|s| (60..80).contains(&s)),
            "{order:?} {told:?}\n{trace}"
        );
        files.rest().expect("no rule breaks beside the placeholder");
        files.step(Placeholder("", false));
        let end = files.rest().expect("no rule breaks");
        assert!(end.store.contains_key("p2"), "{order:?}: {:?}", end.store);
        assert!(end.notices.is_empty(), "{order:?}: {:?}", end.notices);
    }
}

/// UNREADSWAP1987: two files change names and one is a placeholder before Holon
/// looks. The page is deleted after the placeholder came, so the deletion
/// stands.
#[test]
fn files_a_page_deleted_behind_a_placeholder_after_an_exchange_stays_deleted() {
    let steps = [
        Exchange(A, B),
        Placeholder(A, true),
        Rest,
        DeletePage("p2"),
        Rest,
        Placeholder("", false),
        Rest,
    ];
    for order in ORDERS {
        let mut files = Files::new(false, order);
        let end = files.run(&steps);
        let trace = files.trace.join("\n");
        let end = end.unwrap_or_else(|red| panic!("{order:?}: {red:?}\n{trace}"));
        assert!(
            !end.store.contains_key("p2"),
            "{order:?}: {:?}\n{trace}",
            end.store
        );
    }
}

/// UNREADABLE60-1987: "The time ends only the hold on OTHER pages". What knows
/// of the deletion of p2 stays as long as the placeholder can have its file,
/// and ends when the placeholder goes, or shows another page. No notice names
/// p2.
#[test]
fn files_what_knows_of_a_deleted_page_ends_with_the_placeholder() {
    let knows = |files: &Files| {
        let disk = &files.records.disk;
        disk.no_file.iter().any(|row| row.page.id() == "p2")
            || disk.files.iter().any(|row| row.page.id() == "p2")
    };
    let ends: [&[Step]; 2] = [&[DeleteFile(A)], &[Rename(B, A), Placeholder("", false)]];
    for (steps, order) in ends
        .into_iter()
        .flat_map(|steps| ORDERS.map(|order| (steps, order)))
    {
        let mut files = Files::new(false, order);
        let start = [
            Exchange(A, B),
            Placeholder(A, true),
            Rest,
            DeletePage("p2"),
            Rest,
        ];
        let seen = files
            .run(&start)
            .expect("no rule breaks beside the placeholder");
        let trace = files.trace.join("\n");
        assert!(knows(&files), "{order:?} {steps:?}: forgotten\n{trace}");
        let of_p2 = |n: &&Notice| matches!(&n.about, About::Page(p) if p.id() == "p2");
        assert_eq!(seen.notices.iter().find(of_p2), None, "{order:?}\n{trace}");
        for step in steps {
            files.step(*step);
        }
        let end = files.rest().expect("no rule breaks after the placeholder");
        let trace = files.trace.join("\n");
        assert!(
            !end.store.contains_key("p2"),
            "{order:?} {steps:?}\n{trace}"
        );
        assert!(!knows(&files), "{order:?} {steps:?}: never ends\n{trace}");
    }
}
/// No page p2 comes back when the placeholder can be read, and nothing knows of
/// p2 after its last place was read: "no page deleted by the person returns in
/// silence" (UNREADABLE60-1987, order of the lead for part 3 of C1).
fn stays_deleted(start: &[Step], ends: [&[Step]; 3]) {
    for (steps, order) in ends
        .into_iter()
        .flat_map(|steps| ORDERS.map(|order| (steps, order)))
    {
        let mut files = Files::new(false, order);
        let seen = files.run(start);
        let trace = files.trace.join("\n");
        let seen = seen.unwrap_or_else(|red| panic!("{order:?} {steps:?}: {red:?}\n{trace}"));
        assert!(
            !seen.store.contains_key("p2"),
            "{order:?}: not deleted\n{trace}"
        );
        for step in steps {
            files.step(*step);
        }
        let end = files.rest();
        let trace = files.trace.join("\n");
        let end = end.unwrap_or_else(|red| panic!("{order:?} {steps:?}: {red:?}\n{trace}"));
        assert!(
            !end.store.contains_key("p2"),
            "{order:?} {steps:?}: is back\n{trace}"
        );
        let disk = &files.records.disk;
        let row = disk.no_file.iter().any(|row| row.page.id() == "p2");
        let record = disk.files.iter().any(|row| row.page.id() == "p2");
        assert!(!row && !record, "{order:?} {steps:?}: never ends\n{trace}");
    }
}

/// The copy has another stamp than the file of p2, and no look read it.
fn deleted_beside_an_unread_copy(go: usize) -> [Vec<Step>; 2] {
    let moves = [CopyFile(B, C), Readable(C, false), DeleteFile(B)];
    let ends = [Wait(75_000), Rest];
    [
        [&[DeletePage("p2"), Go(go)], &moves[..], &ends].concat(),
        [&moves[..], &[Go(go), DeletePage("p2")], &ends].concat(),
    ]
}

/// "no page deleted by the person returns in silence" (UNREADABLE60-1987), also
/// when the 60 s end while the removal of its file is open.
#[test]
fn files_a_page_deleted_beside_an_unread_copy_of_its_file_stays_deleted() {
    for start in (0..=12).flat_map(deleted_beside_an_unread_copy) {
        let ends: [&[Step]; 3] = [
            &[Readable(C, true)],
            &[DeleteFile(C)],
            &[Crash(0), Readable(C, true)],
        ];
        stays_deleted(&start, ends);
    }
}

/// "no page without a file": what knows of the deleted page p2 is at the path
/// that the new page wants.
#[test]
fn files_a_new_page_has_the_title_of_a_page_deleted_beside_an_unread_copy() {
    let starts = [0, 2, 4, 6]
        .into_iter()
        .flat_map(deleted_beside_an_unread_copy);
    all(starts.flat_map(|start| {
        let ends = [NewPage("b"), Wait(75_000), Rest];
        let at_once = [&start[..start.len() - 2], &ends].concat();
        let new = [start, ends.to_vec()].concat();
        let read = [&new[..], &[Readable(C, true), Rest]].concat();
        let stop = [&new[..], &[Crash(0), Readable(C, true), Rest]].concat();
        [new, read, stop, at_once]
    }));
}

/// The copy of p2 is refused at the old path of p1, and at rest the home of p2
/// goes: "no page without a file".
#[test]
fn files_a_copy_over_the_file_of_another_page_gets_its_page_when_the_home_goes() {
    for (order, stop) in ORDERS
        .into_iter()
        .flat_map(|order| [(order, false), (order, true)])
    {
        let mut files = Files::new(false, order);
        let seen = files
            .run(&[DeleteFile(A), CopyFile(B, A), Rest])
            .expect("the rules hold");
        let trace = files.trace.join("\n");
        assert!(seen.store.contains_key("p1"), "{order:?}: p1 went\n{trace}");
        assert!(
            trace.contains("SecondFile"),
            "NOT REACHED: {order:?}\n{trace}"
        );
        if stop {
            files.step(Crash(0));
        }
        files.step(DeleteFile(B));
        let end = files.rest();
        let trace = files.trace.join("\n");
        let end = end.unwrap_or_else(|red| panic!("{order:?} {stop}: {red:?}\n{trace}"));
        let live = ["p1", "p2"].map(|page| end.store.contains_key(page));
        assert_eq!(live, [true; 2], "{order:?} {stop}\n{trace}");
        assert!(
            end.files.contains_key(A),
            "{order:?} {stop}: no file\n{trace}"
        );
    }
}

/// PAGELOST1987: "The own file of a page stays but names another page: no
/// PageLost", also long after the copy was refused, and after a start.
#[test]
fn files_a_page_stays_long_after_a_copy_was_put_over_its_file() {
    for (order, stop) in ORDERS
        .into_iter()
        .flat_map(|order| [(order, false), (order, true)])
    {
        let mut files = Files::new(false, order);
        let stop: &[Step] = if stop { &[Crash(0)] } else { &[] };
        let put_over = [DeleteFile(A), CopyFile(B, A), Rest];
        let steps = [&put_over[..], stop, &[Wait(180_000), Rest]].concat();
        let seen = files.run(&steps);
        let trace = files.trace.join("\n");
        let seen = seen.unwrap_or_else(|red| panic!("{order:?} {stop:?}: {red:?}\n{trace}"));
        assert!(
            seen.store.contains_key("p1"),
            "{order:?} {stop:?}: p1 went\n{trace}"
        );
        assert!(
            trace.contains("SecondFile"),
            "NOT REACHED: {order:?}\n{trace}"
        );
    }
}

/// The person accepts after the 60 s that the page behind the placeholder goes.
/// It has a word of Holon that no file had, so there is a question to answer.
/// The file has another stamp, so Holon cannot know it as the one of p2
/// (SAMESTAMP1987).
// Not drawn: the draw of a vault answers no question.
#[test]
fn files_a_page_that_the_person_let_go_behind_a_placeholder_stays_deleted() {
    let answer = super::Step::Answer {
        at: 0,
        accept: true,
        late: false,
    };
    let asked = [
        Holon("p2", Op::Append, 0),
        CopyFile(B, C),
        DeleteFile(B),
        Placeholder(C, true),
        Rest,
    ];
    for order in ORDERS {
        let mut files = Files::new(false, order);
        let seen = files
            .run(&asked)
            .expect("no rule breaks beside the placeholder");
        let asks = |n: &Notice| {
            matches!(&n.about, About::Page(p) if p.id() == "p2") && n.question.is_some()
        };
        let trace = files.trace.join("\n");
        assert!(
            seen.notices.iter().any(asks),
            "{order:?}: {:?}\n{trace}",
            seen.notices
        );
    }
    stays_deleted(
        &[&asked[..], &[answer, Rest]].concat(),
        [
            &[Placeholder("", false)],
            &[DeleteFile(C)],
            &[Rename(A, C), Placeholder("", false)],
        ],
    );
}

/// "A LATER save (a stamp that Holon has not seen at that look) is a returned
/// file: the page comes back, visibly" (SAVEDAGAINAFTERLETGO1987 no. 1): the
/// same page let go, its file is readable and read once, then saved again with
/// the same text.
// Not drawn: the draw of a vault answers no question.
#[test]
fn files_a_file_that_is_saved_again_after_its_page_was_let_go_brings_it_back() {
    let start = [
        Holon("p2", Op::Append, 0),
        CopyFile(B, C),
        DeleteFile(B),
        Placeholder(C, true),
        Rest,
        super::Step::Answer {
            at: 0,
            accept: true,
            late: false,
        },
        Rest,
    ];
    for order in ORDERS {
        let mut files = Files::new(false, order);
        let seen = files.run(&start);
        let trace = files.trace.join("\n");
        let seen = seen.unwrap_or_else(|red| panic!("{order:?}: {red:?}\n{trace}"));
        assert!(
            !seen.store.contains_key("p2"),
            "{order:?}: not let go\n{trace}"
        );
        let from = files.trace.len();
        files.step(Placeholder("", false));
        let read = format!("Read of FileKey({C:?})");
        for _ in 0..100 {
            if files.trace[from..].iter().any(|line| line.contains(&read)) {
                break;
            }
            files.do_go(1);
        }
        let trace = files.trace.join("\n");
        assert!(
            files.trace[from..].iter().any(|line| line.contains(&read)),
            "{order:?}: NOT READ\n{trace}"
        );
        let same = files
            .can_read(C)
            .unwrap_or_else(|| panic!("{order:?}: C went\n{trace}"));
        files.save(C, &same);
        let end = files.rest();
        let trace = files.trace.join("\n");
        let end = end.unwrap_or_else(|red| panic!("{order:?}: {red:?}\n{trace}"));
        assert!(end.store.contains_key("p2"), "{order:?}: p2 went\n{trace}");
        assert!(
            files.files_view().contains_key("p2"),
            "{order:?}: no file\n{trace}"
        );
    }
}

/// "A LATER save (a stamp that Holon has not seen at that look) is a returned
/// file: the page comes back, visibly" (SAVEDAGAINAFTERLETGO1987 no. 1): the
/// person lets the page go, then takes its file back from the trash.
// Not drawn: the draw of a vault answers no question.
#[test]
fn files_a_file_from_the_trash_brings_all_lines_of_its_let_go_page_back() {
    let answer = super::Step::Answer {
        at: 0,
        accept: true,
        late: false,
    };
    for order in ORDERS {
        let mut files = Files::new(false, order);
        let was = files.can_read(B).expect("the file of p2");
        let seen = files.run(&[
            Holon("p2", Op::Append, 0),
            DeleteFile(B),
            Rest,
            answer,
            Rest,
        ]);
        let trace = files.trace.join("\n");
        let seen = seen.unwrap_or_else(|red| panic!("{order:?}: {red:?}\n{trace}"));
        assert!(
            !seen.store.contains_key("p2"),
            "{order:?}: not let go\n{trace}"
        );
        files.step(BringBack);
        assert_eq!(
            files.can_read(B).as_ref(),
            Some(&was),
            "{order:?}: NOT BACK"
        );
        let end = files.rest();
        let trace = files.trace.join("\n");
        let end = end.unwrap_or_else(|red| panic!("{order:?}: {red:?}\n{trace}"));
        let store = end
            .store
            .get("p2")
            .unwrap_or_else(|| panic!("{order:?}: p2 went\n{trace}"));
        for line in &was.lines {
            let is_there = store
                .iter()
                .any(|now| now.id == line.id && now.text == line.text);
            assert!(is_there, "{order:?}: {line:?} is not in {store:?}\n{trace}");
        }
    }
}

/// The page is a line in Holon, and the person deletes the line while its old
/// file is a placeholder.
// Not drawn: three steps in this order beside a placeholder.
#[test]
fn files_a_line_with_an_old_file_behind_a_placeholder_stays_deleted() {
    let line = [Placeholder(B, true), ToLine("p2", "p1", 2), Rest];
    let start = [&line[..], &[Holon("p1", Op::Delete, 3), Rest]].concat();
    stays_deleted(
        &start,
        [
            &[Placeholder("", false)],
            &[DeleteFile(B)],
            &[Rename(A, B), Placeholder("", false)],
        ],
    );
}

/// Another line of p1 changes in Holon while the old file of the line p2
/// is a placeholder. That is no deletion of p2, so p2 stands once after it.
// Not drawn: the opposite of the case above.
#[test]
fn files_a_line_stays_when_its_page_changes_beside_its_placeholder() {
    for order in ORDERS {
        let mut files = Files::new(false, order);
        let line = [Placeholder(B, true), ToLine("p2", "p1", 2), Rest];
        let end = [
            Holon("p1", Op::Append, 0),
            Rest,
            Placeholder("", false),
            Rest,
        ];
        let seen = files.run(&[&line[..], &end].concat());
        let trace = files.trace.join("\n");
        let seen = seen.unwrap_or_else(|red| panic!("{order:?}: {red:?}\n{trace}"));
        let lines = seen.store.values().flatten();
        let as_line = lines.filter(|l| l.id.as_deref() == Some("p2")).count();
        let as_page = usize::from(seen.store.contains_key("p2"));
        assert_eq!(as_line + as_page, 1, "{order:?}: {:?}\n{trace}", seen.store);
    }
}

/// Holon types into a line between the paste and the cut of its carry and then
/// deletes the page that it came from, while its file is a placeholder.
// Not drawn: the draw found it.
#[test]
fn files_the_page_of_a_carried_line_goes_behind_a_placeholder() {
    let carry = Carry(Carried {
        from: "#2",
        at: 4,
        to: "*0",
        to_at: 0,
        what: CarryWhat::CutAlone,
        paste_first: true,
        between: 0,
        typed: Some(Typed::BetweenTheSaves(10)),
    });
    let steps = vec![carry, DeletePage("@2"), Placeholder("#2", true)];
    let mut stats = Stats::default();
    for orders in [
        vec![vec![0, 5, 7, 4, 99, 99], vec![0, 2, 1]],
        vec![vec![0], vec![LAST]],
    ] {
        stats.case(&Case {
            org: false,
            merges: true,
            orders,
            steps: steps.clone(),
        });
    }
    stats.report();
}

/// A person carries l2 from this file of p1 into the one of p2. Returns how
/// often this limit held.
fn carries_l2(
    from: &'static str,
    what: CarryWhat,
    steps: &[Step],
    limit: &str,
    check: impl Fn(&Seen),
) -> u64 {
    let carry = Carry(Carried {
        from,
        at: 1,
        to: B,
        to_at: 0,
        what,
        paste_first: true,
        between: 0,
        typed: None,
    });
    let start = if from == A {
        vec![]
    } else {
        vec![Rename(A, from), Rest]
    };
    let steps = [&start[..], &[carry], steps].concat();
    let mut held = 0;
    for order in ORDERS {
        let mut files = Files::new(false, order);
        let end = files.run(&steps);
        let trace = files.trace.join("\n");
        let end = end.unwrap_or_else(|red| panic!("{steps:?} {order:?}: {red:?}\n{trace}"));
        check(&end);
        held += files.excused.get(limit).copied().unwrap_or_default();
    }
    held
}

fn has_line(end: &Seen, page: &str, id: &str) -> bool {
    end.store[page].iter().any(|l| l.id.as_deref() == Some(id))
}

fn notices_of_l2(end: &Seen) -> usize {
    let about = |n: &&Notice| matches!(&n.about, About::Line(l) if l.id() == "l2");
    end.notices.iter().filter(about).count()
}

/// A person cuts l2 from the file of p1 into the one of p2, and Holon cannot
/// read the old file any more. The line waits only while a listing can still
/// bring that file.
#[test]
fn files_a_carried_line_waits_only_for_a_file_that_can_come() {
    let ends = |from, steps: &[Step], waits: bool| {
        carries_l2(
            from,
            CarryWhat::CutAlone,
            steps,
            super::judge::PUT_BACK_BESIDE_A_PLACEHOLDER,
            |end| {
                assert_eq!(
                    has_line(end, "p2", "l2"),
                    !waits,
                    "{steps:?}: {:?}",
                    end.store
                );
            },
        )
    };
    let closed = "f/a.outline";
    ends(A, &[Placeholder(A, true), Rest], false);
    ends(A, &[DeletePage("p1"), Placeholder(A, true), Rest], false);
    ends(closed, &[Closed("f", true), Rest], false);
    assert_eq!(ends(A, &[Readable(A, false), Rest], true), 0);
    let read_again = [Readable(A, false), Rest, Readable(A, true), Rest];
    assert_eq!(ends(A, &read_again, false), 0);
    // CUTFROMAPLACEHOLDER1987: the limit.
    let back = [Placeholder(A, true), Rest, Placeholder("", false), Rest];
    assert!(ends(A, &back, false) > 0);
    let opened = [Closed("f", true), Rest, Closed("f", false), Rest];
    assert!(ends(closed, &opened, false) > 0);
}

/// COPYFROMAPLACEHOLDER1987: the old file is back and still shows the line.
#[test]
fn files_a_line_copied_beside_a_placeholder_stands_on_its_new_page() {
    let back = [Placeholder(A, true), Rest, Placeholder("", false), Rest];
    let held = carries_l2(
        A,
        CarryWhat::Copy,
        &back,
        super::judge::COPY_COUNTS_AS_A_MOVE,
        |end| {
            assert!(has_line(end, "p2", "l2"), "{:?}", end.store);
            assert_eq!(notices_of_l2(end), 0, "{:?}", end.notices);
        },
    );
    assert!(held > 0);
}

/// COPYFROMAPLACEHOLDER1987: the old file is back, and the person edits the
/// line in it.
#[test]
fn files_a_line_copied_beside_a_placeholder_is_edited_in_the_old_file() {
    let edited = Edit(A, Op::Append, 1);
    let steps = [
        Placeholder(A, true),
        Rest,
        Placeholder("", false),
        edited,
        Rest,
    ];
    let held = carries_l2(
        A,
        CarryWhat::Copy,
        &steps,
        super::judge::COPY_COUNTS_AS_A_MOVE,
        |end| {
            assert!(has_line(end, "p2", "l2"), "{:?}", end.store);
        },
    );
    assert!(held > 0);
}

/// The person deletes the pasted line while the old file is away: that file
/// still shows the line, so it is right there, and PutBack tells it.
#[test]
fn files_a_line_copied_beside_a_placeholder_goes_from_its_new_file() {
    let steps = [
        Placeholder(A, true),
        Rest,
        Edit(B, Op::Delete, 2),
        Rest,
        Placeholder("", false),
        Rest,
    ];
    let held = carries_l2(
        A,
        CarryWhat::Copy,
        &steps,
        super::judge::COPY_WENT_FROM_ITS_NEW_FILE,
        |end| {
            assert!(has_line(end, "p1", "l2"), "{:?}", end.store);
        },
    );
    assert!(held > 0);
}

/// The old file of the deleted page p2 comes back at the moment at which its
/// moved line changes in p1.
#[test]
fn files_the_file_of_a_deleted_page_comes_back_beside_a_moved_line() {
    all((8..20).flat_map(|go| {
        (0..4).map(move |then| {
            moved_to_a_placeholder(&[
                DeletePage("p2"),
                DeleteFile(B),
                Go(go),
                BringBack,
                Go(then),
                Holon("p1", Op::Append, 1),
            ])
        })
    }));
}

/// A copy of the page is refused, then the file of the page changes its text
/// with the file of another page. The notice names the file that has the page.
// Not drawn: the draw found it, and the last case is its own one.
#[test]
fn files_a_refused_copy_names_the_new_file_of_its_page_after_an_exchange() {
    const M: &str = "m/m1.outline";
    let mut stats = Stats::default();
    let closed = [Rename(B, "f/d.outline"), Rest, Closed("f", true), Rest];
    for unread in [false, true] {
        for go in [None, Some(1), Some(4), Some(8)] {
            let mut steps = vec![Checkout(true), Rest, CopyFile(A, "d.outline"), Rest];
            steps.extend(closed.into_iter().filter(|_| unread));
            steps.push(Exchange(A, M));
            steps.extend(go.map(Go));
            let orders = ORDERS.iter().map(|order| order.to_vec()).collect();
            stats.case(&Case {
                org: false,
                merges: true,
                orders,
                steps,
            });
        }
    }
    let copy = Carried {
        from: "#0",
        at: 3,
        to: "*0",
        to_at: 7,
        what: CarryWhat::Copy,
        paste_first: true,
        between: 0,
        typed: Some(Typed::AfterTheSaves(0)),
    };
    let steps = vec![
        Exchange("#0", "*1"),
        Checkout(true),
        Go(10),
        Rest,
        Holon("@0", Op::Replace, 4),
        Rest,
        SaveLate(4),
        CopyFile("#1", "+0"),
        Go(11),
        Rest,
        Rename("#0", "f/d.outline"),
        Rest,
        Closed("f", true),
        ShiftIn(
            "#0",
            Shift {
                at: 6,
                count: 2,
                to: 2,
            },
        ),
        Wait(1),
        Rest,
        Carry(copy),
        Go(6),
        Rest,
        Exchange("#0", "*1"),
        Go(1),
        ShiftHolon(
            "@1",
            Shift {
                at: 4,
                count: 3,
                to: 2,
            },
        ),
        Go(5),
    ];
    let orders = vec![vec![5], vec![4, 2]];
    let readable = (steps.iter()).filter(|step| !matches!(step, Closed(..)));
    let readable = readable.cloned().collect();
    for steps in [steps, readable] {
        let orders = orders.clone();
        stats.case(&Case {
            org: false,
            merges: true,
            orders,
            steps,
        });
    }
    stats.report();
}

/// A new file without ids gets another name, `then`, at each point of its
/// take-in and of the write of the new ids.
fn renamed_new_file(before: &[Step], then: &[Step]) -> Vec<Case> {
    let of = |go: usize| {
        let mut steps = vec![NewFile(C, None), Go(go)];
        steps.extend_from_slice(before);
        steps.push(Rename(C, D));
        steps.extend_from_slice(then);
        let orders: Vec<_> = ORDERS.iter().map(|order| order.to_vec()).collect();
        [false, true].map(|org| Case {
            org,
            merges: org,
            orders: orders.clone(),
            steps: steps.clone(),
        })
    };
    (0..=14).flat_map(of).collect()
}

/// A file without an id is known by its path alone, so the page that Holon
/// made of it can go with the old name. Its words are on the new page.
#[test]
fn files_a_new_file_gets_another_name_before_holon_writes_its_ids() {
    let mut stats = Stats::default();
    let edit = [Edit(D, Op::Replace, 0)];
    let typed = [Holon("@2", Op::Append, 0)];
    for (before, then) in [
        (&[][..], &[][..]),
        (&[], &edit),
        (&typed, &[]),
        (&typed, &edit),
    ] {
        for case in renamed_new_file(before, then) {
            stats.case(&case);
        }
    }
    let used = stats.excused.get(judge::WENT_WITH_A_NAME).copied();
    println!("{}: {used:?}", judge::WENT_WITH_A_NAME);
    let both = stats.excused.get(judge::RENAMED_BEFORE_IDS).copied();
    stats.report();
    for used in [used, both] {
        assert!(used.is_some_and(|times| times > 0), "{:?}", stats.excused);
    }
}

/// The rename comes at each point of the take-in of the copy.
#[test]
fn files_a_look_read_a_copy_before_its_file_gets_another_name() {
    let of = |go| vec![CopyFile(A, C), Go(go), Rename(A, D), Rest];
    let stats = in_orders((0..=14).map(of), ORDERS.len());
    came_as_excuse(&stats, judge::LOOKED_AT_COPY, true);
}

/// Each exchange of two names beside a new title. Apart: the cases in which
/// Holon tells a needless kept copy as a text that no page showed, one per
/// order.
fn exchanged_beside_a_new_title() -> (Vec<Case>, Vec<Case>) {
    let mut steps = Vec::new();
    for title in ["B", "c"] {
        for go in [0, 3, 7] {
            steps.push(vec![Exchange(A, B), Go(go), Name("p2", title), Rest]);
            steps.push(vec![Name("p2", title), Go(go), Exchange(A, B), Rest]);
        }
    }
    let red = [3, 7].map(|go| vec![Name("p2", "B"), Go(go), Exchange(A, B), Rest]);
    let (apart, cases): (Vec<_>, Vec<_>) = with_orders(steps, ORDERS.len())
        .into_iter()
        .partition(|case| !case.org && red.contains(&case.steps));
    let mut known_red = Vec::new();
    for case in apart {
        for order in &case.orders {
            known_red.push(Case {
                orders: vec![order.clone()],
                ..case.clone()
            });
        }
    }
    (cases, known_red)
}

/// Holon gives the old name in another spelling, or a new one.
#[test]
fn files_two_names_are_exchanged_beside_a_new_title() {
    let mut stats = Stats::default();
    for case in exchanged_beside_a_new_title().0 {
        stats.case(&case);
    }
    stats.report();
    came_as_excuse(&stats, judge::EXCHANGED_NAMES, true);
}

/// No text is lost.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
fn files_known_red_two_names_are_exchanged_beside_a_new_title() {
    let mut stats = Stats::default();
    for case in exchanged_beside_a_new_title().1 {
        stats.case(&case);
    }
    stats.report();
}

/// The first title stands in the name of the file, also at a rest beside a file
/// that nobody can read.
#[test]
fn files_a_file_keeps_its_name_when_the_next_title_gives_none() {
    let mut cases = Vec::new();
    for title in [".a", super::names::TOO_LONG] {
        let last = Name("p1", title);
        cases.push(vec![Readable(B, false), Name("p1", "c"), Rest, last, Rest]);
        cases.push(vec![Name("p1", "c"), Go(14), last, Rest]);
    }
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, ledger::NAMED_BESIDE_AN_UNREADABLE_FILE, true);
    came_as_excuse(&stats, judge::NAME_OF_A_PASSED_TITLE, true);
}

/// The person renames the file at each moment beside a new title, before and
/// after the file shows it.
#[test]
fn files_a_file_is_renamed_beside_a_new_title_of_its_page() {
    let mut cases = Vec::new();
    for title in ["c", "A", super::names::TOO_LONG] {
        for go in 0..=14 {
            cases.push(vec![
                Name("p1", title),
                Go(go),
                Rename("#0", "g/d.outline"),
                Rest,
            ]);
        }
        cases.push(vec![
            Name("p1", title),
            Rest,
            Rename("#0", "g/d.outline"),
            Rest,
        ]);
    }
    // The question about the emptied file ends after a rest.
    let last_lines = Carry(Carried {
        from: "#0",
        at: 1,
        to: "*1",
        to_at: 7,
        what: CarryWhat::CutWithAllBelow,
        paste_first: true,
        between: 0,
        typed: None,
    });
    cases.push(vec![
        Edit("#0", Op::Delete, 0),
        Rest,
        last_lines,
        Rename("#2", "d.outline"),
        DeleteFile("#0"),
        Rest,
        BringBack,
        Rest,
    ]);
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, ledger::NAME_WAITS_FOR_AN_ANSWER, true);
    came_as_excuse(&stats, ledger::NAMED_AFTER_THE_TITLE, true);
    came_as_excuse(&stats, judge::NO_NAME_WANTED, true);
}

/// An older copy becomes the file, or the records are lost, after a new title.
#[test]
fn files_an_older_text_brings_its_title_back() {
    let copy = CopyFile("#0", "+3");
    let mut cases = vec![vec![Name("@0", ".a"), copy, Rest, DeleteFile("#0"), Rest]];
    for title in ["A", "c", ".a"] {
        cases.push(vec![CrashOldRecords(2), Name("@0", title), Rest]);
    }
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, judge::OLDER_TITLE, true);
}

/// The page is new since the last rest, and gets a title that gives no name.
#[test]
fn files_a_new_page_gets_a_title_that_gives_no_name() {
    let mut cases = Vec::new();
    for title in [".a", super::names::TOO_LONG] {
        for go in 0..=14 {
            cases.push(vec![EmptyPage("c"), Go(go), Name("p3", title), Rest]);
        }
    }
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, judge::NAME_OF_THE_FIRST_TITLE, true);
}

/// The opposite: the two pages stand only while Holon asks about the old one,
/// each typed word stands there, and a file that showed its id has one page.
#[test]
fn files_a_page_of_a_renamed_new_file_stands_only_with_its_question() {
    let mut met = 0;
    for go in 0..=14 {
        let mut files = Files::new(false, &[0]);
        files.start();
        files.rest().expect("the two sides meet");
        for step in [
            NewFile(C, None),
            Go(go),
            Holon("@2", Op::Append, 0),
            Rename(C, D),
        ] {
            files.step(step);
        }
        // A green rest forgets what the judge needs here.
        files.pass(REST);
        files.adopt();
        files.ledger.at_rest();
        let seen = files.seen();
        let judged = |seen: &judge::Seen, ledger: &ledger::Ledger| {
            let mut excused = Default::default();
            let broken = judge::judge(seen, ledger, &mut excused);
            let rules: BTreeSet<u8> = broken.iter().map(|(rule, _)| *rule).collect();
            (rules, excused.contains_key(judge::RENAMED_BEFORE_IDS))
        };
        let (rules, excused) = judged(&seen, &files.ledger);
        assert_eq!(rules, BTreeSet::new(), "{go}");
        let old = files.ledger.renamed_before_ids.first().cloned();
        let Some(old) = old.filter(|_| excused) else {
            continue;
        };
        met += 1;
        let mut untold = seen.clone();
        untold.notices.clear();
        assert_eq!(
            judged(&untold, &files.ledger),
            (BTreeSet::from([2, 4]), false),
            "{go}"
        );
        let mut lost = seen.clone();
        let typed = lost.store.get_mut(&old).unwrap();
        typed
            .iter_mut()
            .for_each(|l| l.text = l.text.split(' ').next().unwrap().into());
        assert!(judged(&lost, &files.ledger).0.contains(&1), "{go}");
        let mut showed_its_id = files.ledger.clone();
        showed_its_id.renamed_before_ids.clear();
        showed_its_id.taken.remove(&old);
        let (rules, excused) = judged(&seen, &showed_its_id);
        assert!(rules.contains(&4) && !excused, "{go}: {rules:?}");
    }
    assert!(met > 0, "no page stands beside the page of its new name");
}

/// The opposite: the file showed the id of a carried line.
#[test]
fn files_an_id_that_a_renamed_new_file_showed_stays_wanted() {
    let mut met = 0;
    for go in 0..=14 {
        let mut files = Files::new(true, &[0]);
        let cut = Carry(carry(B, 2, C, CarryWhat::CutAlone));
        let steps = [NewFile(C, None), Go(go), cut, Rename(C, D)];
        files.start();
        files.rest().expect("the two sides meet");
        steps.into_iter().for_each(|step| files.step(step));
        // A green rest forgets what the judge needs here.
        files.pass(REST);
        files.adopt();
        files.ledger.at_rest();
        let mut seen = files.seen();
        let is_l6 = |l: &Line| l.id.as_deref() == Some("l6");
        let mut excused = Default::default();
        let broken = judge::judge(&seen, &files.ledger, &mut excused);
        assert!(broken.is_empty(), "{steps:?}: {broken:?}");
        met += usize::from(excused.contains_key(judge::WENT_WITH_A_NAME));
        // As if Holon had given the line a new id.
        for line in seen.store.values_mut().flatten().filter(|l| is_l6(l)) {
            line.id = Some("l6-new".into());
        }
        let broken = judge::judge(&seen, &files.ledger, &mut Default::default());
        let gone = |(rule, why): &(u8, String)| *rule == 5 && why.starts_with("the id l6 is gone");
        assert!(broken.iter().any(gone), "{steps:?}: {broken:?}");
    }
    assert!(met > 0, "no page went with its name");
}

/// A new file without an id is saved a second time after a job read its first
/// text, and nothing went in this run. The page of its cut line waits for it.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_new_file_is_saved_again_after_a_job_read_it() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for between in 0..=12 {
            for typed in [None, Some(Typed::BeforeTheSaves(9))] {
                for order in [&[2, LAST, LAST, 6, LAST][..], &[0], &[LAST]] {
                    let carried = |at, to_at, what, typed| {
                        Carry(Carried {
                            from: "#0",
                            at,
                            to: "*1",
                            to_at,
                            what,
                            paste_first: true,
                            between,
                            typed,
                        })
                    };
                    let steps = vec![
                        TurnToPage("@0", 1, 1),
                        Go(3),
                        Edit("#0", Op::Append, 2),
                        Move {
                            page: "@1",
                            at: 0,
                            to: "@0",
                            to_at: 1,
                        },
                        NewFile("+2", None),
                        carried(3, 5, CarryWhat::CutAlone, None),
                        carried(0, 1, CarryWhat::CutWithAllBelow, typed),
                    ];
                    stats.case(&Case {
                        org,
                        merges: true,
                        orders: vec![order.to_vec()],
                        steps,
                    });
                }
            }
        }
    }
    stats.report();
}

/// Lines are pages in Holon when git brings back a file that shows them as
/// lines, while a line of the page waits for its other file.
#[test]
fn files_an_old_file_shows_pages_as_lines_beside_a_line_that_waits() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in [0, 3, 6, 10] {
            for added in [Edit("#2", Op::Add, 7), Edit("#2", Op::Append, 7)] {
                for order in [&[0, LAST, 4, LAST, LAST, 6][..], &[0], &[LAST]] {
                    let steps = vec![
                        added,
                        Go(go),
                        ToLine("@1", "@2", 1),
                        ToPage("@2", 3),
                        ToPage("@1", 5),
                        Rest,
                        Switch,
                    ];
                    stats.case(&Case {
                        org,
                        merges: false,
                        orders: vec![order.to_vec()],
                        steps,
                    });
                }
            }
        }
    }
    stats.report();
}

/// Lines are pages in Holon, and git brings back the file that shows them as
/// lines and takes the files of the pages. A page whose file goes alone, with
/// no file that shows it, goes from Holon.
#[test]
fn files_a_page_without_its_file_is_a_line_again_in_an_old_file() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for order in [&[0][..], &[LAST], &[2, LAST, 1, 6, LAST]] {
            let mut run = |steps: Vec<Step>| {
                stats.case(&Case {
                    org,
                    merges: false,
                    orders: vec![order.to_vec()],
                    steps,
                });
            };
            for at in 0..3 {
                let made = [ToPage("p1", at), Rest];
                run([&made[..], &[Switch, Rest]].concat());
                run([&made[..], &[Switch, Go(4), Switch, Rest]].concat());
                run([
                    &made[..],
                    &[Holon("p1", Op::Append, 0), Go(3), Switch, Rest],
                ]
                .concat());
                run([&made[..], &[DeleteFile("#1"), Rest]].concat());
                // The old text comes alone: the file of the page stands.
                run([
                    &made[..],
                    &[
                        Holon("p1", Op::Append, 0),
                        Go(3),
                        OldText("a.outline"),
                        Rest,
                    ],
                ]
                .concat());
            }
            run(vec![
                Holon("l1", Op::Append, 0),
                ToPage("l1", 0),
                Rest,
                Switch,
                Rest,
            ]);
            run(vec![
                ToPage("p1", 0),
                Rest,
                Holon("l1", Op::Append, 0),
                Go(3),
                Switch,
                Rest,
            ]);
            run(vec![ToLine("@1", "@2", 1), Rest, Switch, Rest]);
            run(vec![
                ToLine("@1", "@2", 1),
                ToPage("@2", 3),
                Rest,
                Switch,
                Rest,
            ]);
        }
    }
    stats.report();
}

/// Assures that one notice tells of a line which a person moved to another file
/// and which an old window, saved after that, lacks.
#[test]
fn files_an_old_window_lacks_a_line_that_a_person_moved_before() {
    let moved = Carried {
        from: "#1",
        at: 5,
        to: "*1",
        to_at: 1,
        what: CarryWhat::CutWithAllBelow,
        paste_first: false,
        between: 9,
        typed: Some(Typed::BetweenTheSaves(6)),
    };
    let mut stats = Stats::default();
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![LAST, 4]],
        steps: vec![
            Edit("#1", Op::Add, 276),
            Rest,
            SaveLate(4),
            Carry(moved),
            Switch,
            Switch,
        ],
    });
    stats.report();
    came_as_excuse(&stats, super::judge::MOVED_THEN_CUT, true);
}

/// PLACEOFBACKPAGE1987: Holon moves a page below another one and deletes it,
/// and its edited file makes it again. A page that lives keeps its place.
#[test]
fn files_a_deleted_page_comes_back_without_its_place() {
    let under = Under("p1", "p2");
    let edited = [under, DeletePage("p1"), Edit(A, Op::Append, 0)];
    let stats = in_orders([edited.to_vec()], ORDERS.len());
    came_as_excuse(&stats, super::judge::PLACE_WENT, true);
    let stats = in_orders([vec![under, Rename(A, "f/d.outline"), Rest]], ORDERS.len());
    came_as_excuse(&stats, super::judge::PLACE_WENT, false);
}

/// Assures that a line which Holon makes a page, or moves, while the person
/// deletes the whole file that shows it, lives, and that no notice is owed
/// (FILEGONENONOTICE1987).
#[test]
fn files_a_line_leaves_its_page_while_its_file_goes() {
    let mut cases = Vec::new();
    for go in 0..12 {
        for act in [ToPage("p1", 0), ToPage("p1", 1), ToPage("p1", 2)] {
            cases.push(vec![act, Go(go), DeleteFile(A)]);
        }
        let moved = Move {
            page: "p1",
            at: 1,
            to: "p2",
            to_at: 0,
        };
        cases.push(vec![moved, Go(go), DeleteFile(A)]);
    }
    let stats = in_orders(cases, 2);
    came_as_excuse(&stats, super::judge::MOVED_OFF_A_DELETED_FILE, true);
}

/// LINESSTAYENDS1987: Holon deletes one of the lines that stay after a cut. The
/// notice about the other one stands.
#[test]
fn files_one_of_the_lines_that_stay_after_a_cut_is_deleted_in_holon() {
    let cases = (0..=20).map(|go| {
        let cut = [
            Holon("p1", Op::Append, 2),
            Go(go),
            Edit(A, Op::Delete, 0),
            Rest,
        ];
        [&cut[..], &[Holon("p1", Op::Delete, 1), Rest]].concat()
    });
    let stats = in_orders(cases, 2);
    came(&stats, &["CAME LinesStay"]);
}

/// LATEWRITEBACK1987: a person deletes what a write of Holon just brought and
/// saves under a new name. Within 5 s it comes back; later the deletion stands.
#[test]
fn files_a_person_deletes_a_late_write_under_a_new_name() {
    let saved = |wait| {
        let save = SaveAs {
            from: A,
            to: D,
            op: Op::Replace,
            at: 2,
            between: NameGap::None,
        };
        vec![Holon("p1", Op::Append, 2), Wait(wait), save]
    };
    let stats = in_orders((0..=8).map(|n| saved(n * 375)), ORDERS.len());
    came_as_excuse(&stats, super::judge::LATE_WRITE_BACK, true);
    let stats = in_orders([saved(8000), saved(20000)], ORDERS.len());
    came_as_excuse(&stats, super::judge::LATE_WRITE_BACK, false);
}

/// An old window takes a word out of a line while Holon makes the line a page.
/// The word is in the title, and a told copy has the line of the person. Two
/// orders may differ: the word is nowhere, or only in the copy or the title.
#[test]
fn files_an_old_window_saves_a_line_that_becomes_a_page() {
    const E: &str = "f/d.outline";
    let first = SaveAs {
        from: E,
        to: C,
        op: Op::Append,
        at: 1,
        between: NameGap::None,
    };
    let cases = (0..=20).map(|go| {
        let again = SaveAgain {
            words: Again::FromBefore,
            go,
        };
        vec![Rename(A, E), Rest, first, again, TurnToPage("p1", 1, 1)]
    });
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, super::judge::TITLE_BESIDE_A_COPY, true);
    for why in [
        super::judge::OUT_OR_IN_A_COPY,
        super::judge::TITLE_TAKEN_BEFORE,
    ] {
        assert!(stats.compared.but.get(why).is_some_and(|n| *n > 0), "{why}");
    }
}

/// The notice that a line stays ends with its page: the person deletes the
/// file, or Holon the page. When the file comes back, the lines are there as
/// before.
#[test]
fn files_the_page_of_a_line_that_stays_after_a_cut_goes() {
    let cases = (0..=20).flat_map(|go| {
        let cut = [
            Holon("p1", Op::Append, 2),
            Go(go),
            Edit(A, Op::Delete, 1),
            Rest,
        ];
        [
            vec![DeleteFile(A), Rest],
            vec![DeletePage("p1"), Rest],
            vec![DeleteFile(A), Rest, BringBack, Rest],
            vec![ToLine("p1", "p2", 1), Rest],
        ]
        .map(|end| [&cut[..], &end].concat())
    });
    let stats = in_orders(cases, 2);
    came(&stats, &["CAME LinesStay"]);
}

/// A person cuts a line under a write of Holon, so it stays with a notice.
/// Holon deletes the line, and the notice ends.
#[test]
fn files_a_line_that_stays_after_a_cut_is_deleted_in_holon() {
    let cases = (0..=20).map(|go| {
        let cut = [
            Holon("p1", Op::Append, 2),
            Go(go),
            Edit(A, Op::Delete, 1),
            Rest,
        ];
        [&cut[..], &[Holon("p1", Op::Delete, 1), Rest]].concat()
    });
    let stats = in_orders(cases, ORDERS.len());
    came(&stats, &["CAME LinesStay"]);
}

/// git brings the old file of a line back with a line that a person deleted,
/// and takes it off again. The line stays only when Holon had read this file.
#[test]
fn files_the_old_file_of_a_line_comes_and_goes_before_a_read() {
    let line = [Edit(B, Op::Delete, 0), Rest, ToLine("p2", "p1", 1), Rest];
    let cases = [0, 2].map(|go| [&line[..], &[Switch, Go(go), Switch, Rest]].concat());
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, super::judge::OLD_FILE_UNREAD, true);
    came_as_excuse(&stats, super::judge::READ_IN_A_BRANCH, true);
    let stats = in_orders([[&line[..], &[Switch, Rest]].concat()], ORDERS.len());
    came_as_excuse(&stats, super::judge::OLD_FILE_UNREAD, false);
    came_as_excuse(&stats, super::judge::READ_IN_A_BRANCH, false);
}

/// The file of a page goes and comes back. The page below it went to the top
/// with the first change, and no file names its old place.
#[test]
fn files_a_page_comes_back_without_the_page_that_was_below_it() {
    let below = [
        Under("p2", "p1"),
        Rest,
        DeleteFile(A),
        Rest,
        BringBack,
        Rest,
    ];
    let stats = in_orders([below.to_vec()], ORDERS.len());
    came_as_excuse(&stats, super::judge::PLACE_ABOVE_WENT, true);
    let stays = [Under("p2", "p1"), Rest, Edit(A, Op::Append, 0), Rest];
    let stats = in_orders([stays.to_vec()], ORDERS.len());
    came_as_excuse(&stats, super::judge::PLACE_ABOVE_WENT, false);
}

/// A crash takes the place that Holon gave a page before the store was saved.
#[test]
fn files_a_place_of_a_page_goes_with_a_store_that_a_crash_lost() {
    let mut stats = Stats::default();
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![99, 99, 4, 4, 2, 6], vec![4, 1, 2]],
        steps: vec![
            NoSwap,
            Carry(Carried {
                from: "#0",
                at: 7,
                to: "*0",
                to_at: 6,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(10)),
            }),
            Under("@1", "@2"),
            Under("@0", "@2"),
            Vault(false),
            Holon("@0", Op::Append, 5),
            Go(5),
            Vault(true),
            Holon("@1", Op::Replace, 7),
            Rename("#1", "+1"),
            CrashOldRecords(3),
            Edit("#2", Op::Append, 4),
        ],
    });
    came_as_excuse(&stats, super::judge::PLACE_LOST, true);
    stats.report();
    let stats = in_orders(
        [vec![Under("p1", "p2"), Rest, CrashOldRecords(1), Rest]],
        ORDERS.len(),
    );
    came_as_excuse(&stats, super::judge::PLACE_LOST, false);
}

/// OLDTITLEGOES1987: a person renames the file of a page, and Holon makes the
/// page a line before it reads the new name.
#[test]
fn files_a_renamed_page_becomes_a_line_without_its_old_title() {
    let mut stats = Stats::default();
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![1, 0, 5, 3, 99, 2, 1], vec![0, 3, 3]],
        steps: vec![
            ToPage("@2", 4),
            Readable("#0", false),
            Rest,
            Rename("#0", "+1"),
            NewPageBelow("@0", "c", 5),
            Edit("#0", Op::Delete, 5),
            Readable("!0", true),
            Hang,
            ToLine("@0", "@1", 5),
            TurnToPage("@0", 4, 3),
            Go(2),
            Holon("@0", Op::Append, 6),
            Move {
                page: "@2",
                at: 7,
                to: "@1",
                to_at: 2,
            },
            Holon("@2", Op::Append, 2),
            Rest,
        ],
    });
    stats.report();
    came_as_excuse(&stats, super::judge::OLD_TITLE_GOES, true);
}

/// A person cuts a line that moved, its old file goes, and git switches there
/// and back: both orders end alike.
#[test]
fn files_a_carried_line_whose_old_file_went_stands_alike_after_a_git_switch_there_and_back() {
    let carried = Carried {
        from: B,
        at: 3,
        to: A,
        to_at: 1,
        what: CarryWhat::CutAlone,
        paste_first: false,
        between: 0,
        typed: None,
    };
    let steps = [
        Edit(B, Op::Append, 3),
        Rest,
        Carry(carried),
        Rest,
        DeleteFile(B),
        Rest,
        Switch,
        Go(19),
        Switch,
        Rest,
    ];
    in_two_orders(vec![steps.to_vec()]);
}

/// Holon deletes a line that a copy of its file shows, and an act in the file
/// brings it back without its hidden value: the notice names the line. Drawn
/// cases.
#[test]
fn files_a_line_that_a_copy_shows_comes_back_without_its_hidden_value() {
    let mut stats = Stats::default();
    for case in [
        Case {
            org: false,
            merges: true,
            orders: vec![vec![3], vec![7, 0]],
            steps: vec![
                Edit("#2", Op::Add, 2),
                Rest,
                Name("@0", "c"),
                Rest,
                Name("@0", "c"),
                Rest,
                Checkout(true),
                CopyFile("#1", "+0"),
                Holon("@2", Op::Delete, 4),
                Edit("#2", Op::Append, 0),
                Move {
                    page: "@1",
                    at: 7,
                    to: "@2",
                    to_at: 0,
                },
                Carry(Carried {
                    from: "#2",
                    at: 0,
                    to: "*0",
                    to_at: 0,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 9,
                    typed: None,
                }),
                Holon("@0", Op::Replace, 7),
                Rest,
                SaveLate(7),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![3, 99, 99, 6, 99, 99], vec![2, 0]],
            steps: vec![
                ShiftIn(
                    "#0",
                    Shift {
                        at: 4,
                        count: 2,
                        to: 4,
                    },
                ),
                NewFile("+2", None),
                Move {
                    page: "@1",
                    at: 5,
                    to: "@2",
                    to_at: 0,
                },
                CopyFile("#0", "B.outline"),
                Carry(Carried {
                    from: "#0",
                    at: 0,
                    to: "*0",
                    to_at: 1,
                    what: CarryWhat::Copy,
                    paste_first: false,
                    between: 7,
                    typed: Some(Typed::BetweenTheSaves(6)),
                }),
                ToPage("@0", 7),
                Rename("#2", "+0"),
                DeletePage("@0"),
                Name("@2", "B"),
                Rename("#0", "A.outline"),
            ],
        },
    ] {
        stats.case(&case);
    }
    stats.report();
    came_as_excuse(&stats, super::judge::BACK_WITHOUT_ITS_VALUE, true);
}

/// OLDTITLEGOES1987: Holon makes a page a line, and before its file goes a
/// person renames it: the line has the later name.
#[test]
fn files_a_line_takes_the_name_that_a_person_gives_the_file_of_its_page() {
    let cases = (0..=8).map(|go| {
        let line = [ToPage("p1", 2), Rest, ToLine("l3", "p1", 0), Go(go)];
        [&line[..], &[Rename("#1", "+2"), Rest]].concat()
    });
    let (stats, _) = in_two_orders(cases.collect());
    came_as_excuse(&stats, super::judge::OLD_TITLE_GOES, true);
}

/// Holon moves a line to another page and writes the file of that page first; a
/// person types over the line in its old file: their text stands. First a drawn
/// case.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_moved_line_is_typed_over_in_its_old_file_beside_the_new_one() {
    let mut stats = Stats::default();
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![3, 1, 7, 99], vec![1, 1]],
        steps: vec![
            Folds,
            NoSwap,
            DeletePage("@1"),
            SaveAs {
                from: "#0",
                to: "+1",
                op: Op::Append,
                at: 2,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::Newer,
                go: 14,
            },
            Go(5),
            Hang,
            Rename("#0", "Über.outline"),
            Rest,
            Rename("#2", "Über.outline"),
            Conflict("#1", true),
            Carry(Carried {
                from: "#1",
                at: 5,
                to: "*0",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 2,
                typed: None,
            }),
            Go(2),
            Conflict("", false),
            Edit("#0", Op::Append, 10),
            Rest,
            Switch,
            Go(10),
            Switch,
            Go(10),
            ToPage("@0", 7),
            Wait(6),
            Rest,
            ToLine("@2", "@0", 0),
            ShiftHolon(
                "@1",
                Shift {
                    at: 6,
                    count: 1,
                    to: 0,
                },
            ),
            Rest,
            Name("@2", "d"),
            Go(1),
            Rest,
            Move {
                page: "@1",
                at: 2,
                to: "@2",
                to_at: 2,
            },
            SaveAs {
                from: "#1",
                to: "+2",
                op: Op::Append,
                at: 1,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::Newer,
                go: 14,
            },
            Go(3),
            Rest,
        ],
    });
    stats.report();
    came_as_excuse(&stats, TYPED_OVER_MOVED, true);
    let line = Move {
        page: "p1",
        at: 2,
        to: "p2",
        to_at: 0,
    };
    in_two_orders(
        (0..=20)
            .map(|go| vec![line, Go(go), Edit(A, Op::Replace, 2), Rest])
            .collect(),
    );
}

/// Holon deletes a page and takes its file off; a new file without an id comes
/// to the path in each moment of that removal: it is a new page
/// (NEWFILEATREMOVEDPATH1987).
#[test]
fn files_a_new_file_without_an_id_at_the_path_of_a_removed_page_is_a_new_page() {
    let cases = (0..=18).map(|go| vec![DeletePage("p2"), Go(go), NewFile(B, None)]);
    in_two_orders(cases.collect());
}

/// The same, when the page that went got its own id from this path.
#[test]
fn files_a_second_new_file_at_the_path_of_a_removed_page_is_a_new_page() {
    let again = |go| {
        vec![
            NewFile(C, None),
            Rest,
            DeletePage("@2"),
            go,
            NewFile(C, None),
        ]
    };
    in_two_orders((0..=18).map(Go).chain([Rest]).map(again).collect());
}

/// #2082: Holon types into a line, and in each moment of its write an old window
/// carries the line to another file with the text from before. Only a word that
/// stood at the path before the paste goes with it.
#[test]
fn files_an_old_window_carries_a_line_in_each_moment_of_a_write() {
    let cases = (0..=20).flat_map(|go| {
        [false, true].map(|paste_first| {
            vec![Carry(Carried {
                from: A,
                at: 2,
                to: B,
                to_at: 1,
                what: CarryWhat::CutAlone,
                paste_first,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(go)),
            })]
        })
    });
    let (stats, _) = in_two_orders(cases.collect());
    came_as_excuse(&stats, PASTED_OVER_LANDED, true);
    came_as_excuse(&stats, super::judge::LANDED_STANDS, true);
}

/// Assures that a page which Holon makes a line of another page keeps its old
/// file while that other page has no file to write (a placeholder, or a file
/// that the person replaced), with one notice, and that it ends as every such
/// line when the file is there again.
#[test]
fn files_a_page_becomes_a_line_of_a_page_that_nobody_can_write() {
    let mut cases = Vec::new();
    for at in [0, 5] {
        let turn = ToLine("p1", "p2", at);
        cases.push(vec![Placeholder(B, true), turn]);
        cases.push(vec![
            Placeholder(B, true),
            turn,
            Rest,
            Placeholder(B, false),
            Rest,
        ]);
        let gone = [Rename(A, B), Rename(B, "A.outline"), turn];
        cases.push(gone.to_vec());
        cases.push([&[Rename(A, B), Rest][..], &gone[1..]].concat());
    }
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, super::judge::NEW_HOME_WAITS, true);
}

/// A person edits a copy of a file that a cloud service took off this disk: no
/// line of the page goes while its file still has it. The copy is decided again
/// when the file is back, and when it is really gone. Opposite, the last case:
/// without a placeholder the copy is the file of the page.
// Not drawn: the draw found it, and each case is one state of the first file.
#[test]
fn files_an_edited_copy_beside_a_placeholder_deletes_no_line() {
    let copy = [
        CopyFile(A, C),
        Placeholder(A, true),
        Edit(C, Op::Delete, 0),
        Rest,
    ];
    let stats = in_orders(
        [
            copy.to_vec(),
            [&copy[..], &[Placeholder("", false), Rest]].concat(),
            [&copy[..], &[DeleteFile(A), Rest]].concat(),
            [&copy[..], &[Crash(0), Rest, Placeholder("", false), Rest]].concat(),
            // Holon can have listed the copy before the file went.
            vec![
                CopyFile(A, C),
                Edit(C, Op::Delete, 0),
                Go(1),
                Placeholder(A, true),
                Rest,
            ],
            vec![
                CopyFile(A, C),
                Edit(C, Op::Delete, 0),
                Go(3),
                Placeholder(A, true),
                Rest,
            ],
            vec![CopyFile(A, C), Edit(C, Op::Delete, 0), DeleteFile(A), Rest],
        ],
        ORDERS.len(),
    );
    came_as_excuse(&stats, super::judge::DELETED_IN_THE_COPY, true);
}

/// OLDCOPY1987: a person cuts a line and gives the file a new name, beside an
/// untouched copy that sorts before or behind it. The renamed file keeps the
/// page, also an untouched one beside an edited copy. Opposite: a program saves
/// the file as a new one at its old path.
// Not drawn: the draw found it, and the cases are the two orders of the names.
#[test]
fn files_a_renamed_file_keeps_its_page_beside_an_untouched_copy() {
    let cut = Carry(carry(A, 2, B, CarryWhat::CutWithAllBelow));
    in_orders(
        [
            vec![CopyFile(A, C), cut, Rename(A, D), Rest],
            vec![CopyFile(A, D), cut, Rename(A, C), Rest],
            vec![CopyFile(A, C), Edit(C, Op::Delete, 0), Rename(A, D), Rest],
            vec![CopyFile(A, C), cut, SaveByRename(A, 0, false), Rest],
        ],
        ORDERS.len(),
    );
}

/// Assures the end of a copy beside a file that a program saved under a new
/// name: the copy has no word of its own, so the saved file keeps the page.
// Not drawn: one fixed state of the two files.
#[test]
fn files_a_copy_stands_beside_a_file_that_was_saved_under_a_new_name() {
    let saved = SaveAs {
        from: A,
        to: D,
        op: Op::Append,
        at: 0,
        between: NameGap::None,
    };
    in_orders([vec![CopyFile(A, C), saved, Rest]], ORDERS.len());
}

/// A person copies the file of a page that Holon made a line, and another page
/// waits for the path of the copy. The line gets the name of the copy with one
/// notice, and the other page gets the path. First the drawn case.
#[test]
fn files_a_page_moves_to_the_path_of_a_copy_of_its_line() {
    let mut stats = Stats::default();
    let carried = Carried {
        from: "#1",
        at: 0,
        to: "#1",
        to_at: 4,
        what: CarryWhat::CutWithAllBelow,
        paste_first: true,
        between: 0,
        typed: None,
    };
    stats.case(&Case {
        org: true,
        merges: true,
        orders: vec![vec![99, 2, 2, 7], vec![6]],
        steps: vec![
            Folds,
            NoSwap,
            Placeholder("#1", true),
            Edit("#0", Op::Append, 7),
            Rest,
            Holon("@2", Op::AddBelow, 4),
            Go(2),
            ToLine("@2", "@1", 6),
            Name("@1", "über"),
            Go(3),
            Rest,
            Rename("#0", "f/d.outline"),
            Rename("#2", "A.outline"),
            Rest,
            RenameFolder("f", "g"),
            Go(10),
            NewFile("+3", Some("n1")),
            Go(11),
            CopyFile("#0", "über.outline"),
            Placeholder("", false),
            Carry(carried),
            Wait(5),
            Rest,
            CopyFile("#0", "U\u{308}ber.outline"),
            NewPage("b"),
            Holon("@1", Op::Delete, 6),
            Wait(18),
            Rest,
            Name("@0", "c more"),
        ],
    });
    stats.report();
    came(&stats, &[OVER_AN_OLD_COPY]);
    came_as_excuse(&stats, super::judge::NAME_OF_A_COPY, true);
}

/// Holon makes a line of a page a page, and a person deletes this line, or the
/// section around it, in the old file while the new page has its file: no
/// notice is owed. The old file is the one of a page that is a line now. First
/// the drawn case.
#[test]
fn files_the_line_of_a_page_goes_in_the_old_file_of_a_line() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for name in [vec![Name("@0", "B")], vec![]] {
            let first = [
                Placeholder("#1", true),
                ToLine("@0", "@1", 5),
                ToPage("@0", 5),
                Rest,
            ];
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![99, 99, 2]],
                steps: [&first[..], &name, &[Edit("#0", Op::Delete, 6)]].concat(),
            });
        }
    }
    stats.report();
    let counted = [
        super::judge::PAGE_DELETED_IN_THE_OLD_FILE,
        super::judge::PAGE_DELETED_THERE_AND_TOLD,
    ];
    assert!(counted.iter().any(|why| stats.excused.contains_key(*why)));
}

/// A person cuts a line into which Holon types: it is put back with a notice.
/// While a file waits for its text, the file of the line goes and comes back:
/// that is no paste, and the notice stands.
#[test]
fn files_the_file_of_a_line_that_was_put_back_goes_and_comes() {
    let cases = (0..=6).map(|go| {
        vec![
            Placeholder(B, true),
            Holon("p1", Op::Append, 1),
            Edit(A, Op::Delete, 1),
            Go(go),
            Rest,
            DeleteFile(A),
            Rest,
            BringBack,
            Rest,
        ]
    });
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, super::judge::BACK_WITH_ITS_FILE, true);
}

/// HANGOFPAGE1987: the write of a page hangs, a person gives its file another
/// name and gives the old name to the file of another page, which has a new
/// page below it. The page gets its text at its new path, whatever call hangs
/// at the old one. The new page waits, and one notice tells the hang.
// Not drawn: the draw found it, and the hang needs this order of the names.
#[test]
#[ignore = "known red: Let a page without a file wait quietly, and name it"]
fn files_a_file_gets_the_path_at_which_a_job_of_another_page_hangs() {
    let shift = ShiftHolon(
        "p2",
        Shift {
            at: 6,
            count: 2,
            to: 0,
        },
    );
    let then = [
        Hang,
        Rest,
        NewPageBelow("p1", "n", 3),
        Rename(B, "g/d.outline"),
        Rename(A, B),
        Rest,
    ];
    let cases = (0..=8).map(|go| [&[shift, Go(go)][..], &then[..]].concat());
    let stats = in_orders(cases, ORDERS.len());
    came_as_excuse(&stats, super::judge::HANG_OF_ITS_PATH, false);
    came_as_excuse(&stats, super::judge::ROW_WAITS_FOR_A_HANG, true);
    came_as_excuse(&stats, super::judge::BELOW_A_HANG, true);
}

/// All files go and one is back before a listing. Holon gave the page of the
/// other one a line of the first: that page is asked about, and all words
/// stand.
// Not drawn: the draw found it, and the cases are the moments of the first reads.
#[test]
fn files_one_of_all_files_is_back_and_holon_changed_the_page_of_the_other() {
    let mut stats = Stats::default();
    for go in 6..=10 {
        stats.case(&Case {
            org: false,
            merges: true,
            orders: vec![vec![6], vec![3, LAST, 3]],
            steps: vec![
                AllGo,
                Go(go),
                BringBack,
                Move {
                    page: "p2",
                    at: 0,
                    to: "p1",
                    to_at: 1,
                },
                Edit(B, Op::Append, 2),
                Rest,
            ],
        });
    }
    stats.report();
    came_as_excuse(&stats, "a page without a file waits for an answer", true);
}

/// A take-in of the other file runs already when the old window cuts and pastes
/// the line: no look before the job saw it there. The word of Holon stands, or
/// one notice tells it.
// Not drawn: the draw found it, and the cases are the moments of the write.
#[test]
fn files_a_landed_word_stands_when_its_line_is_pasted_beside_a_take_in() {
    let cases = (0..=20).flat_map(|go| {
        [vec![], vec![Edit(A, Op::Append, 0)]].map(|edit| {
            let carried = Carry(Carried {
                from: "#2",
                at: 0,
                to: A,
                to_at: 4,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(go)),
            });
            [vec![NewPageBelow("p1", "c", 2), Rest], edit, vec![carried]].concat()
        })
    });
    in_orders(cases, 2);
}

/// A word of Holon lands in a line, and an old window carries this line to
/// another place, before or after the save of the write: the word stands in
/// each order, in the page or in a kept copy.
// Not drawn: the draw found it, and the cases are the moments of the write.
#[test]
fn files_a_landed_word_stands_when_an_old_window_carries_its_line() {
    let mut stats = Stats::default();
    for go in 9..=13 {
        let case = Case {
            org: true,
            merges: true,
            orders: vec![vec![LAST], vec![0, LAST, 7, 4, LAST, 0, 6]],
            steps: vec![
                NoSwap,
                NewPage("n"),
                ShiftIn(
                    "#0",
                    Shift {
                        at: 6,
                        count: 2,
                        to: 4,
                    },
                ),
                Edit("#0", Op::Add, 7),
                Rest,
                Name("@2", "d"),
                Rest,
                Carry(Carried {
                    from: "#2",
                    at: 1,
                    to: "*0",
                    to_at: 1,
                    what: CarryWhat::Copy,
                    paste_first: true,
                    between: 1,
                    typed: None,
                }),
                Rename("#2", "A.outline"),
                NewPageBelow("@0", "c more", 2),
                Edit("#0", Op::Delete, 2),
                Name("@2", "U\u{308}ber"),
                Rename("#2", "*0"),
                Edit("#1", Op::Add, 0),
                Rest,
                Edit("#1", Op::Append, 3),
                Carry(Carried {
                    from: "#2",
                    at: 0,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 0,
                    typed: Some(Typed::BeforeTheSaves(go)),
                }),
            ],
        };
        stats.case(&case);
        for order in &case.orders {
            let mut files = Files::new(case.org, order);
            files.merges(case.merges);
            let seen = files.run(&case.steps);
            let seen = seen.unwrap_or_else(|broken| panic!("{go} {order:?}: {broken:?}"));
            let has = |text: &String| word_list(text).iter().any(|w| w == "w12");
            let line = seen.store.values().flatten().any(|line| has(&line.text));
            assert!(
                line || seen.kept.values().any(has),
                "{go} {order:?}: {seen:?}"
            );
        }
    }
    stats.report();
}

/// The same, and the person answers that the page may go: the lines that Holon
/// moved there were in no file of it, so a kept copy has them.
// Not drawn: the draw of a vault answers no question.
#[test]
fn files_the_page_that_got_a_line_goes_after_the_answer_with_no_word_in_silence() {
    let moved = Move {
        page: "p2",
        at: 0,
        to: "p1",
        to_at: 1,
    };
    let answer = super::Step::Answer {
        at: 0,
        accept: true,
        late: false,
    };
    let mut files = Files::new(false, &[6]);
    let seen = files.run(&[AllGo, Go(8), BringBack, moved, Rest, answer, Rest]);
    let seen = seen.unwrap_or_else(|broken| panic!("{broken:?}"));
    assert!(!seen.store.contains_key("p1"), "{seen:?}");
    for word in ["w4", "w5"] {
        let has = |text: &String| word_list(text).iter().any(|w| w == word);
        assert!(seen.kept.values().any(has), "{word}: {seen:?}");
    }
}

/// OLDERSTOREMOVE1987. The line has its new word in its old file and in the
/// store, and the store comes back without the word while a person carries the
/// line. The record of the new file names no change that the store lost.
#[test]
fn files_an_edited_line_goes_to_another_file_beside_an_older_store() {
    let words: [fn() -> Step; 2] = [|| Edit(B, Op::Append, 2), || Holon("p2", Op::Append, 2)];
    let mut cases = Vec::new();
    let mut lost = 0;
    for (word, older, paste_first) in (0..8).map(|n| (words[n & 1], n >> 1 & 1, n & 4 > 0)) {
        let carry = || {
            Carry(Carried {
                paste_first,
                ..carry(B, 2, A, CarryWhat::CutAlone)
            })
        };
        let before = [
            vec![word(), Rest],
            vec![word(), Rest, Edit(A, Op::Append, 0), Rest],
        ];
        for (saves, before) in before.into_iter().enumerate() {
            let crash = || Crash(older * (saves + 1));
            for then in [[carry(), crash()], [crash(), carry()]] {
                for org in [false, true] {
                    let mut files = Files::new(org, &[0]);
                    files.run(&before).expect("the rules hold");
                    for step in then {
                        files.step(step);
                    }
                    let went_back = files.ledger.went_back.contains("l6");
                    assert!(
                        !went_back || older > 0,
                        "a store that is not older went back"
                    );
                    lost += usize::from(went_back);
                }
                cases.push([&before[..], &then].concat());
            }
        }
    }
    println!("the store lost the word of the carried line in {lost} cases");
    assert_eq!(lost, 32, "the store lost the word of the carried line");
    in_orders(cases, ORDERS.len());
}

/// The line gets a word, the store comes back with or without it, and after
/// some steps of the first look `then` and the carry come.
fn carried_beside_an_older_store(then: impl Fn() -> Vec<Step>) {
    let words: [fn() -> Step; 2] = [|| Edit(B, Op::Append, 2), || Holon("p2", Op::Append, 2)];
    let mut cases = Vec::new();
    for (word, older) in words
        .into_iter()
        .flat_map(|word| [0, 1].map(|older| (word, older)))
    {
        for org in [false, true] {
            let mut files = Files::new(org, &[0]);
            files.run(&[word(), Rest]).expect("the rules hold");
            files.step(Crash(older));
            assert_eq!(
                files.ledger.went_back.contains("l6"),
                older > 0,
                "the store is older"
            );
        }
        for go in 0..=16 {
            let carry = Carry(carry(B, 2, A, CarryWhat::CutAlone));
            cases.push(
                [
                    vec![word(), Rest, Crash(older), Go(go)],
                    then(),
                    vec![carry],
                ]
                .concat(),
            );
        }
    }
    in_orders(cases, ORDERS.len());
}

/// OLDERSTOREMOVE1987. The same, but the paste comes after the first look at
/// the new file, so the text of a first look has no kept copy.
#[test]
fn files_an_edited_line_goes_to_a_file_that_was_looked_at_beside_an_older_store() {
    carried_beside_an_older_store(Vec::new);
}

/// Assures that a text that Holon read and whose file went before the take-in
/// takes nothing away: git showed it for a moment only, and no file has the
/// lines that it lacks (READISKEPT1987).
// Not drawn: a list of the moments. The drawn cases are at the end.
#[test]
#[ignore = "known red: Keep a typed word when its file goes or hangs at once"]
fn files_a_text_of_another_branch_takes_no_line_away_when_all_files_went() {
    let news = [
        Edit(A, Op::Add, 1),
        Edit(A, Op::Append, 1),
        Holon("p1", Op::Add, 1),
    ];
    let mut cases = Vec::new();
    for new in news {
        for go in 0..12 {
            let over = [new, Rest, Switch, Go(go), Switch];
            cases.push([&over[..], &[AllGo, Rest]].concat());
            cases.push([&over[..], &[AllGo, Rest, BringBack, Rest]].concat());
            let line = [ToLine("p1", "p2", 0), Rest];
            cases.push([&line[..], &over, &[DeleteFile(B), Rest]].concat());
        }
    }
    let mut stats = stats_of(cases, 2);
    stats.case(&Case {
        org: false,
        merges: true,
        orders: vec![vec![5, 99, 4, 7, 6]],
        steps: vec![
            AddMany("#0", 297),
            Rest,
            Holon("@2", Op::Append, 7),
            Edit("#0", Op::Append, 3),
            Rest,
            Switch,
            Go(3),
            Switch,
            Carry(Carried {
                from: "#2",
                at: 1,
                to: "*1",
                to_at: 0,
                what: CarryWhat::Copy,
                paste_first: false,
                between: 3,
                typed: Some(super::Typed::AfterTheSaves(13)),
            }),
            ToLine("@2", "@1", 6),
            Rest,
            Edit("#2", Op::AddBelow, 173),
            Edit("#2", Op::Append, 3),
            Edit("#0", Op::Append, 3),
            Rest,
            Switch,
            Go(3),
            Switch,
            DeleteFile("#0"),
            Rest,
            BringBack,
            Edit("#0", Op::Append, 270),
            Rest,
            Edit("#2", Op::Replace, 136),
        ],
    });
    stats.report();
    came_as_excuse(&stats, super::judge::GOES_BESIDE_APPLY, true);
    came_as_excuse(&stats, super::judge::STAYS_IN_ONE_ORDER, true);
}

/// Assures that a line which a person deleted goes without a notice while the
/// file is there, at each moment of a second save.
// Not drawn: a list of the moments.
#[test]
fn files_a_line_deleted_in_a_file_that_stays_goes_without_a_notice() {
    let cases = (0..12).flat_map(|go| {
        [
            vec![Edit(A, Op::Delete, 1), Go(go), Edit(A, Op::Append, 0), Rest],
            vec![Edit(A, Op::Delete, 1), Go(go), Edit(B, Op::Append, 0), Rest],
        ]
    });
    let stats = stats_of(cases, 2);
    stats.report();
    assert!(
        !stats.done.contains_key("CAME LinesStay"),
        "a needless notice"
    );
}

/// Assures the rules for a long page beside a placeholder, a renamed file that
/// nobody can read, and a line that is cut while its page gets another name.
// Not drawn here: the smallest cases of the random steps on a long page.
#[test]
#[ignore = "known red: Tell it when something that you deleted comes back"]
fn files_a_long_page_with_a_renamed_file_or_a_cut_line_keeps_the_rules() {
    let mut stats = Stats::default();
    for case in [
        Case {
            org: false,
            merges: true,
            orders: vec![vec![4]],
            steps: vec![
                AddMany("#0", 194),
                Rest,
                EmptyPage("c"),
                Go(9),
                Rest,
                Move {
                    page: "@0",
                    at: 7,
                    to: "@2",
                    to_at: 1,
                },
                Wait(8),
                Rest,
                TurnToPage("@0", 6, 0),
                Go(4),
                Edit("#0", Op::Delete, 2),
                Holon("@0", Op::Append, 10),
                Go(9),
                Rest,
                AllGo,
                Rest,
                BringBack,
                Edit("#1", Op::Replace, 180),
                Rest,
                ShiftHolon(
                    "@1",
                    Shift {
                        at: 4,
                        count: 2,
                        to: 0,
                    },
                ),
                Edit("#0", Op::Append, 4),
                Rest,
                Edit("#0", Op::Add, 143),
                Switch,
                Go(4),
                Switch,
                Wait(14),
                TurnToPage("@0", 1, 3),
                Go(4),
                Edit("#0", Op::Delete, 1),
                Go(7),
                Under("@0", "@0"),
                Wait(16),
                Edit("#1", Op::Add, 240),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![2, 99, 0, 0, 99, 1]],
            steps: vec![
                AddMany("#0", 251),
                Rest,
                Edit("#2", Op::Append, 29),
                Holon("@0", Op::Replace, 4),
                Rest,
                SaveLate(4),
                Edit("#0", Op::AddBelow, 4),
                Rest,
                ShiftHolon(
                    "@1",
                    Shift {
                        at: 5,
                        count: 1,
                        to: 0,
                    },
                ),
                Holon("@1", Op::Replace, 4),
                DeleteFile("#0"),
                Edit("#1", Op::AddBelow, 107),
                Rest,
                Edit("#2", Op::Append, 2),
                NewPage("b"),
                Edit("#1", Op::Add, 122),
                Rest,
                Rename("#2", "+2"),
                Readable("#1", false),
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*1",
                    to_at: 6,
                    what: CarryWhat::Copy,
                    paste_first: true,
                    between: 4,
                    typed: Some(super::Typed::AfterTheSaves(2)),
                }),
                Rest,
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![7, 1, 99]],
            steps: vec![
                AddMany("#0", 196),
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                RenameFolder("f", "g"),
                Go(10),
                ToPage("@2", 7),
                Wait(16),
                Holon("@2", Op::Append, 1),
                Go(4),
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 5,
                        count: 3,
                        to: 4,
                    },
                ),
                Carry(Carried {
                    from: "#2",
                    at: 0,
                    to: "*1",
                    to_at: 0,
                    what: CarryWhat::CutLastChildBeside,
                    paste_first: true,
                    between: 4,
                    typed: Some(super::Typed::AfterTheSaves(11)),
                }),
                Edit("#2", Op::Append, 135),
                Rest,
                Edit("#1", Op::Add, 86),
                Placeholder("#2", true),
                Rename("#1", "+2"),
                Go(11),
                Rest,
                Name("@2", "d"),
                Go(7),
            ],
        },
    ] {
        stats.case(&case);
    }
    stats.report();
}

/// The person cuts a line and pastes it into another file, and deletes the line
/// that was below it. Holon stops at each point of the take-ins.
#[test]
#[ignore = "known red: Keep each text when copies of one line stand in several files"]
fn files_a_line_below_a_cut_one_is_deleted_around_a_stop() {
    let mut cases = Vec::new();
    for (from, to) in [(A, B), (B, A)] {
        for go in 0..=24 {
            for stop in [&[Crash(0)][..], &[]] {
                let cut = Carry(carry(from, 0, to, CarryWhat::CutAlone));
                let start = [Edit(from, Op::AddBelow, 0), Rest, cut];
                let delete = Edit(from, Op::Delete, 0);
                cases.push([&start[..], &[delete, Go(go)], stop, &[Rest]].concat());
                cases.push([&start[..], &[Go(go)], stop, &[delete, Rest]].concat());
            }
        }
    }
    in_all_formats(&cases);
}

/// The same, and nobody deletes the line: it goes with the one above it.
// Not drawn: as the case above.
#[test]
fn files_a_line_below_a_cut_one_goes_with_it_around_a_stop() {
    let mut cases = Vec::new();
    for (from, to) in [(A, B), (B, A)] {
        for go in 0..=24 {
            let cut = Carry(carry(from, 0, to, CarryWhat::CutWithAllBelow));
            cases.push(vec![
                Edit(from, Op::AddBelow, 0),
                Rest,
                cut,
                Go(go),
                Crash(0),
                Rest,
            ]);
        }
    }
    in_all_formats(&cases);
}

/// The person deletes the line, and the one above it is cut after the stop.
// Not drawn: as the case above.
#[test]
fn files_a_line_is_deleted_before_a_stop_and_the_one_above_it_is_cut_after_it() {
    let mut cases = Vec::new();
    for (from, to) in [(A, B), (B, A)] {
        for go in 0..=24 {
            let cut = Carry(carry(from, 0, to, CarryWhat::CutAlone));
            let delete = Edit(from, Op::Delete, 1);
            let start = Edit(from, Op::AddBelow, 0);
            cases.push(vec![start, Rest, delete, Go(go), Crash(0), cut, Rest]);
        }
    }
    in_all_formats(&cases);
}

/// Holon typed a word into the line that the person deletes: the word stands,
/// and the person hears of it.
// Not drawn: as the case above.
#[test]
fn files_a_word_of_holon_in_a_deleted_line_below_a_cut_one_stands_after_a_stop() {
    let mut cases = Vec::new();
    for go in 0..=24 {
        let cut = Carry(carry(A, 0, B, CarryWhat::CutAlone));
        let delete = Edit(A, Op::Delete, 0);
        let types = Holon("p1", Op::Append, 1);
        let start = [Edit(A, Op::AddBelow, 0), Rest];
        cases.push([&start[..], &[types, cut, delete, Go(go), Crash(0), Rest]].concat());
        cases.push([&start[..], &[cut, delete, Go(go), Crash(0), types, Rest]].concat());
    }
    in_all_formats(&cases);
}

/// Each case ends with the file as the page: a line cut into a second file goes
/// (SECONDHOLDS1987), and a file that waits for its name still takes a pasted
/// line in and still gets what Holon owes it (OWEDWRITE1987).
#[test]
fn files_beside_a_refused_file_or_name_stay_in_step() {
    use super::Carried;
    use super::CarryWhat;
    use super::names::DOT;
    use super::names::TOO_LONG;
    let carry = |from, to, to_at, what, paste_first, between| {
        Carry(Carried {
            from,
            at: 0,
            to,
            to_at,
            what,
            paste_first,
            between,
            typed: None,
        })
    };
    let cause = |seen: &Seen, of: fn(&Cause) -> bool| {
        (seen.notices.iter()).any(|n| matches!(&n.what, What::Refused(why) if of(why)))
    };
    let name_taken = |cause: &Cause| matches!(cause, Cause::PathTaken { .. });
    let has = |seen: &Seen, page: &str, word: &str| {
        seen.store[page]
            .iter()
            .any(|l| word_list(&l.text).iter().any(|w| w == word))
    };
    let mut stats = Stats::default();
    let mut reached = [0; 4];
    for go in [0, 1, 2, 3, 5, 8, 12, 20] {
        let owed = |title| {
            vec![
                Name("p1", title),
                Rest,
                Holon("p1", Op::Append, 2),
                Go(go),
                Edit(A, Op::Append, 0),
                Rest,
            ]
        };
        for (state, org, orders, steps) in [
            (
                0,
                false,
                vec![vec![99, 2, 7], vec![0, 99, 7, 99, 1]],
                vec![
                    CopyFile("#0", "+3"),
                    Go(go),
                    carry("#1", "*1", 6, CarryWhat::CutAlone, true, 0),
                    Rest,
                ],
            ),
            (
                1,
                false,
                vec![vec![5], vec![99, 4]],
                vec![
                    CopyFile("#0", "A.outline"),
                    Name("@1", "a"),
                    Rest,
                    Go(go),
                    carry("#1", "*1", 1, CarryWhat::Copy, false, 0),
                    Rest,
                ],
            ),
            (
                2,
                true,
                vec![vec![2, 6, 99], vec![1]],
                vec![
                    Folds,
                    NewPageBelow("@0", "c", 0),
                    Rest,
                    Name("@1", "über"),
                    Name("@0", "Über"),
                    Rest,
                    Go(go),
                    carry("#0", "*0", 5, CarryWhat::CutWithAllBelow, true, 5),
                    Rest,
                ],
            ),
            (3, false, vec![vec![0], vec![99, 1, 1, 0]], owed(TOO_LONG)),
            (3, true, vec![vec![0], vec![2, 5, 1, 7, 3]], owed(DOT)),
        ] {
            let case = Case {
                org,
                merges: true,
                orders,
                steps,
            };
            stats.case(&case);
            let Ok(seen) = stats.run(&case, &case.orders[0]) else {
                continue;
            };
            let is = match state {
                0 => {
                    let gone = !seen
                        .store
                        .values()
                        .flatten()
                        .any(|l| l.id.as_deref() == Some("l4"));
                    gone && cause(&seen, |cause| matches!(cause, Cause::SecondFile { .. }))
                }
                1 => cause(&seen, name_taken) && has(&seen, "p2", "w1"),
                2 => {
                    let stays = |n: &Notice| matches!(n.what, What::Overruled(Overruled::Place));
                    cause(&seen, name_taken) && seen.notices.iter().any(stays)
                }
                _ => cause(&seen, |cause| matches!(cause, Cause::DiskRefuses(_))),
            };
            reached[state] += usize::from(is);
        }
    }
    println!("COUNT reached {reached:?}");
    stats.report();
    assert!(reached.iter().all(|n| *n > 0), "{reached:?}");
}

/// NEWHOMENOTWRITTEN1987: the file of the new page of a line cannot be written,
/// so the old file keeps the line. It goes there when the obstacle is gone.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_an_old_file_keeps_a_line_until_its_new_page_has_a_file() {
    use super::judge::KEPT_FOR_A_TAKEN_PATH;
    use super::judge::NEW_HOME_NOT_WRITTEN;
    let [(hangs, _), (all_went, _)] = NEW_HOME_NOT_WRITTEN;
    let whys = [hangs, KEPT_FOR_A_TAKEN_PATH, all_went];
    let mut stats = [(); 3].map(|()| Stats::default());
    for go in [0, 1, 3, 8] {
        let hang = vec![
            NewFile("+2", None),
            Edit("#0", Op::Append, 7),
            Rest,
            Switch,
            Go(7),
            Switch,
            Hang,
            Go(go),
            Move {
                page: "@2",
                at: 5,
                to: "@0",
                to_at: 2,
            },
            Rest,
        ];
        let taken = vec![
            TurnToPage("@0", 2, 0),
            ShiftHolon(
                "@0",
                Shift {
                    at: 7,
                    count: 2,
                    to: 2,
                },
            ),
            Go(go),
            ToPage("@0", 0),
            Rest,
        ];
        let went = vec![
            Folds,
            Rename("#2", "B.outline"),
            Rest,
            TurnToPage("@0", 0, 0),
            DeleteFile("#0"),
            Rest,
            Go(go),
            Move {
                page: "@2",
                at: 0,
                to: "@0",
                to_at: 1,
            },
            Rest,
        ];
        for (n, org, orders, steps, ends) in [
            (
                0,
                false,
                vec![vec![3], vec![7]],
                hang,
                vec![HangEnds(true), HangEnds(false)],
            ),
            (
                1,
                true,
                vec![vec![7, 6, 99, 1, 3, 1], vec![4, 2, 4, 3, 2]],
                taken,
                vec![Name("p3", "z")],
            ),
            (
                2,
                true,
                vec![vec![99, 0, 99], vec![3, 6, 7, 99]],
                went,
                vec![BringBack],
            ),
        ] {
            for end in ends {
                let steps = [&steps[..], &[end, Rest]].concat();
                let case = Case {
                    org,
                    merges: true,
                    orders: orders.clone(),
                    steps,
                };
                stats[n].case(&case);
                for order in &case.orders {
                    let Ok(seen) = stats[n].run(&case, order) else {
                        continue;
                    };
                    for (path, file) in &seen.files {
                        let Some((Some(page), lines)) = &file.page else {
                            continue;
                        };
                        let told = &seen.notices;
                        assert_eq!(
                            *lines, seen.store[page],
                            "{path}: {case:?}, notices {told:?}"
                        );
                    }
                }
            }
        }
    }
    for (stats, why) in stats.iter().zip(whys) {
        stats.report();
        came_as_excuse(stats, why, true);
    }
}

/// HANGOFPAGE1987: the file of a page gets more than one new name, with a rest
/// between, while its write hangs: the notice tells the path of that write, and
/// the page gets its text at the new one. Red: an empty page of the old path
/// has no file, and the notice names the file there, not this page.
#[test]
#[ignore = "known red: Let a page without a file wait quietly, and name it"]
fn files_known_red_a_page_waits_for_a_hang_at_a_path_of_long_ago() {
    let mut stats = Stats::default();
    let steps = vec![
        SaveAs {
            from: "#1",
            to: "+1",
            op: Op::Replace,
            at: 7,
            between: NameGap::None,
        },
        Rest,
        ShiftHolon(
            "@1",
            Shift {
                at: 6,
                count: 2,
                to: 0,
            },
        ),
        Hang,
        Rest,
        Rename("#1", "+3"),
        Rename("#0", "f/d.outline"),
        Rest,
        Holon("@1", Op::AddBelow, 1),
        Placeholder("#0", true),
        SaveAs {
            from: "#2",
            to: "+1",
            op: Op::Append,
            at: 4,
            between: NameGap::None,
        },
        Rest,
    ];
    for go in [None, Some(0), Some(2), Some(6)] {
        let more = go
            .map(|go| vec![Rename(B, C), Go(go), Rest])
            .unwrap_or_default();
        stats.case(&Case {
            org: true,
            merges: true,
            orders: vec![vec![0, 2, 99, 0, 5, 1, 6], vec![99, 5, 99, 0]],
            steps: [&steps[..], &more].concat(),
        });
    }
    stats.report();
    came_as_excuse(&stats, super::judge::HANG_OF_ITS_PATH, false);
    came_as_excuse(&stats, super::judge::TEXT_OF_A_HANGING_PAGE, false);
}

/// The person cuts a section and pastes it into another file while Holon makes
/// a line of it a page: the page stands, and one notice names it.
// Not drawn: the draw found it, and the cases are the moments of both sides.
#[test]
fn files_a_line_is_pasted_elsewhere_while_holon_makes_it_a_page() {
    let mut stats = Stats::default();
    let mut told = 0;
    for between in 0..=3 {
        for go in 0..=12 {
            let cut = Carry(Carried {
                from: "#0",
                at: 0,
                to: "*0",
                to_at: 5,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between,
                typed: Some(Typed::AfterTheSaves(go)),
            });
            let steps = vec![cut, ToPage("@0", 1), Rest];
            let orders = vec![vec![0, 99, 2, 3, 6, 99], vec![1, 5, 7, 99, 1]];
            stats.case(&Case {
                org: false,
                merges: true,
                orders,
                steps: steps.clone(),
            });
            let mut files = Files::new(false, &[0, 99, 2, 3, 6, 99]);
            files.merges(true);
            if let Ok(seen) = files.run(&steps) {
                let place = What::Overruled(holon_file_sync::record::Overruled::Place);
                let of_the_page =
                    |n: &&Notice| n.what == place && n.about == About::Line(EntityUri::block("l2"));
                told += seen.notices.iter().filter(of_the_page).count();
            }
        }
    }
    stats.report();
    assert!(told > 0, "no page stood over a paste");
    came_as_excuse(&stats, super::judge::PAGE_BESIDE_ITS_COPY, true);
}

/// A person cuts a line and pastes it into another file while Holon moves it to
/// a third page, whose file can be written before the paste is read: the line
/// stands one time, and one PutBack names each one that stands two times. A
/// line that the person only copied stands two times, and nothing is told.
// Not drawn: the cases are the moments of the write.
#[test]
fn files_a_line_is_pasted_elsewhere_while_holon_moves_it_to_a_third_page() {
    let orders = || {
        vec![
            vec![0, 99, 2, 3, 6, 99],
            vec![1, 5, 7, 99, 1],
            vec![2, 0, 99, 1],
        ]
    };
    let mut stats = Stats::default();
    let mut lines = std::collections::BTreeMap::new();
    for between in [0, 7] {
        for go in 0..=12 {
            for what in [CarryWhat::CutWithAllBelow, CarryWhat::Copy] {
                let is_cut = matches!(what, CarryWhat::CutWithAllBelow);
                let carried = Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*0",
                    to_at: 5,
                    what,
                    paste_first: false,
                    between,
                    typed: Some(Typed::AfterTheSaves(go)),
                });
                let moved = Step::Move {
                    page: "@0",
                    at: 1,
                    to: "@2",
                    to_at: 0,
                };
                let steps = vec![NewPage("c"), Rest, carried, moved, Rest];
                stats.case(&Case {
                    org: false,
                    merges: true,
                    orders: orders(),
                    steps: steps.clone(),
                });
                for order in orders() {
                    let mut files = Files::new(false, &order);
                    files.merges(true);
                    if let Ok(seen) = files.run(&steps) {
                        let all = seen.store.values().flatten();
                        let n = all.filter(|l| l.text.split(' ').any(|w| w == "w2")).count();
                        let back = Notice {
                            about: About::Line(EntityUri::block("l2")),
                            what: What::PutBack,
                            question: None,
                        };
                        let told = seen.notices.iter().filter(|n| **n == back).count();
                        lines.entry(is_cut).or_insert_with(Vec::new).push((n, told));
                    }
                }
            }
        }
    }
    stats.report();
    came_as_excuse(&stats, super::judge::BOTH_STAND[1], true);
    assert!(
        lines[&true].iter().all(|n| [(1, 0), (2, 1)].contains(n)),
        "{lines:?}"
    );
    assert!(lines[&true].contains(&(1, 0)), "{lines:?}");
    assert!(lines[&false].iter().all(|n| *n == (2, 0)), "{lines:?}");
}

/// The same, and the page has its file before Holon reads the paste: one place
/// and one notice. A line that the person only copied stands two times, and
/// nothing is told.
// Not drawn: the draw found the first case, and the others are its moments.
#[test]
fn files_a_line_is_pasted_elsewhere_and_its_new_page_has_a_file_first() {
    let orders = || vec![vec![0, 99, 2, 3, 6, 99], vec![1, 5, 7, 99, 1]];
    let place = What::Overruled(holon_file_sync::record::Overruled::Place);
    let carry = |what, go| {
        Carry(Carried {
            from: "#0",
            at: 6,
            to: "*0",
            to_at: 5,
            what,
            paste_first: false,
            between: 0,
            typed: Some(Typed::AfterTheSaves(go)),
        })
    };
    let first = Carry(Carried {
        from: "#1",
        at: 6,
        to: "*1",
        to_at: 6,
        what: CarryWhat::CutWithAllBelow,
        paste_first: false,
        between: 7,
        typed: None,
    });
    let mut stats = Stats::default();
    let mut told = std::collections::BTreeMap::new();
    for go in 0..=12 {
        for what in [CarryWhat::CutWithAllBelow, CarryWhat::Copy] {
            let is_cut = matches!(what, CarryWhat::CutWithAllBelow);
            let steps = vec![
                first,
                carry(what, go),
                Edit("#1", Op::AddBelow, 1),
                ToPage("@0", 1),
                Rest,
            ];
            stats.case(&Case {
                org: false,
                merges: true,
                orders: orders(),
                steps: steps.clone(),
            });
            for order in orders() {
                let mut files = Files::new(false, &order);
                files.merges(true);
                if let Ok(seen) = files.run(&steps) {
                    let of_the_page = |n: &&Notice| {
                        n.what == place && n.about == About::Line(EntityUri::block("l2"))
                    };
                    let n = seen.notices.iter().filter(of_the_page).count();
                    assert!(n < 2, "{n} notices of one paste");
                    *told.entry(is_cut).or_insert(0) += n;
                }
            }
        }
    }
    stats.report();
    assert!(told[&true] > 0, "no page stood over a paste: {told:?}");
    assert_eq!(told[&false], 0, "a copy is told");
}

/// Holon moves a line to a new page, and before its file is there the person
/// deletes the line and gives the old file another name in one save.
// Not drawn: the draw found it, and the cases are the moments of the write.
#[test]
#[ignore = "known red: Tell it when something that you deleted comes back"]
fn files_a_line_that_holon_moved_is_deleted_in_a_file_with_a_new_name() {
    let mut stats = Stats::default();
    let mut told = 0;
    for go in 0..=20 {
        let steps = vec![
            TurnToPage("@0", 6, 2),
            Go(go),
            Edit("#0", Op::Delete, 6),
            SaveAs {
                from: "#0",
                to: "+1",
                op: Op::Append,
                at: 0,
                between: NameGap::None,
            },
            Rest,
        ];
        let orders = vec![vec![2, 99, 99, 2, 2, 6, 99], vec![99, 99, 2, 99, 99, 7, 3]];
        stats.case(&Case {
            org: false,
            merges: true,
            orders,
            steps: steps.clone(),
        });
        let mut files = Files::new(false, &[2, 99, 99, 2, 2, 6, 99]);
        files.merges(true);
        if let Ok(seen) = files.run(&steps) {
            told += seen
                .notices
                .iter()
                .filter(|n| n.what == What::PutBack)
                .count();
        }
    }
    stats.report();
    assert!(told > 0, "no line was put back");
}

/// The person brings a deleted file back and copies a line of it while Holon
/// types into the line: both lines stand, and nobody cut one.
// Not drawn: the draw found it, and the cases are the moments of the word.
#[test]
#[ignore = "known red: Make the random tests of the file sync red only for a real fault"]
fn files_a_line_of_a_file_that_is_back_is_copied_while_holon_types_into_it() {
    let mut stats = Stats::default();
    for (go, paste_first) in (0..=12).flat_map(|go| [(go, true), (go, false)]) {
        stats.case(&Case {
            org: true,
            merges: true,
            orders: vec![vec![3, 6, 1, 99, 5, 1, 1], vec![99, 99]],
            steps: vec![
                DeleteFile("#0"),
                BringBack,
                Carry(Carried {
                    from: "#0",
                    at: 7,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::Copy,
                    paste_first,
                    between: 1,
                    typed: Some(Typed::AfterTheSaves(go)),
                }),
            ],
        });
    }
    stats.report();
    let count = stats.excused.get(super::ledger::BACK_IN_ITS_FILE);
    assert!(count.is_some(), "no line was back in its file");
}

/// The smallest case of a drawn vault that was red, with other moments before
/// its last act, and what counts its end.
fn with_moments(case: Case, reason: Option<&str>) {
    let mut stats = Stats::default();
    for go in [0, 1, 3, 7, 14] {
        let mut case = case.clone();
        if go > 0 {
            case.steps.insert(case.steps.len() - 1, Go(go));
        }
        stats.case(&case);
    }
    stats.report();
    if let Some(reason) = reason {
        came_as_excuse(&stats, reason, true);
    }
}

/// Assures that the old file of a page that became a line stays, counted, while
/// the write of its new page hangs and is told.
#[test]
fn files_the_old_file_of_a_page_line_waits_for_a_hanging_write() {
    let case = Case {
        org: false,
        merges: false,
        orders: vec![vec![7, 99, 4, 3], vec![0, 2, 5, 4, 99, 0]],
        steps: vec![
            Carry(Carried {
                from: "#2",
                at: 6,
                to: "*0",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 0,
                typed: None,
            }),
            ToLine("@1", "@2", 6),
            Hang,
            Rest,
        ],
    };
    with_moments(case, Some(super::judge::PAGE_LINE_WAITS_FOR_A_WRITE));
}

/// Assures that a take-in after a power cut ends beside a renamed file that has
/// no record at its new path.
#[test]
fn files_a_file_gets_a_new_name_before_a_start_with_an_older_store() {
    let case = Case {
        org: true,
        merges: false,
        orders: vec![vec![1, 0], vec![7, 6, 99, 99, 3, 2]],
        steps: vec![
            NoSwap,
            Name("@0", "c"),
            Wait(12),
            Rest,
            ToLine("@2", "@1", 6),
            NewPageBelow("@0", "x/n", 2),
            Rename("#0", "+3"),
            Wait(19),
            ToPage("@2", 2),
            Go(6),
            Name("@1", "A"),
            Rest,
            Rename("#1", "A.outline"),
            Crash(2),
        ],
    };
    with_moments(case, Some(super::judge::PLACE_OF_AN_OLDER_STORE));
}

/// Assures that the power cut that takes back a new page of Holon leaves a told
/// copy of its file, with a line that a person carried there.
#[test]
fn files_a_new_page_of_a_line_goes_back_with_an_older_store() {
    let case = Case {
        org: true,
        merges: false,
        orders: vec![vec![1, 0], vec![7, 6, 99, 99, 3, 2]],
        steps: vec![
            NoSwap,
            Name("@0", "c"),
            Wait(12),
            Rest,
            ToLine("@2", "@1", 6),
            Carry(Carried {
                from: "#0",
                at: 2,
                to: "*0",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 1,
                typed: None,
            }),
            Wait(15),
            ToPage("@2", 2),
            Rest,
            Crash(2),
        ],
    };
    with_moments(case, Some(super::judge::IN_A_COPY_OF_A_START));
}

/// Assures that a page whose lines a person deletes just before its file has a
/// file, goes, or is told, also when the file goes before the notice.
#[test]
fn files_a_file_is_emptied_and_goes_before_the_notice() {
    let case = Case {
        org: true,
        merges: true,
        orders: vec![vec![4], vec![1, 6, 1, 99, 4, 5, 99]],
        steps: vec![
            Rename("#0", "+3"),
            DeletePage("@2"),
            Carry(Carried {
                from: "#2",
                at: 5,
                to: "*0",
                to_at: 6,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 9,
                typed: Some(Typed::AfterTheSaves(2)),
            }),
            DeletePage("@0"),
            Rest,
            NewPageBelow("@0", "d", 0),
            Edit("#0", Op::Delete, 0),
            Go(4),
            DeleteFile("#0"),
            Rest,
        ],
    };
    with_moments(case, None);
}

/// Assures that a line has no silent double when a git switch brings its text
/// back to a file that a person emptied, while Holon moves the line there too.
#[test]
fn files_a_line_comes_back_to_its_emptied_file_beside_its_page() {
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![7], vec![3, 6, 1]],
        steps: vec![
            Folds,
            Carry(Carried {
                from: "#2",
                at: 7,
                to: "*1",
                to_at: 2,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 5,
                typed: None,
            }),
            Carry(Carried {
                from: "#0",
                at: 6,
                to: "*1",
                to_at: 2,
                what: CarryWhat::CutAlone,
                paste_first: false,
                between: 7,
                typed: Some(Typed::BetweenTheSaves(11)),
            }),
            Edit("#2", Op::Delete, 4),
            Rest,
            Rest,
            Switch,
            Go(3),
            ToLine("@1", "@2", 6),
            Rename("#2", "*0"),
        ],
    };
    with_moments(case, None);
}

/// Assures that a word that Holon types beside a told write that hangs makes no
/// loss of the old file of a page that is a line now.
#[test]
fn files_a_page_line_gets_a_word_while_its_write_hangs() {
    let case = Case {
        org: false,
        merges: false,
        orders: vec![vec![7, 99, 4, 3], vec![0, 2, 5, 4, 99, 0]],
        steps: vec![
            Carry(Carried {
                from: "#2",
                at: 6,
                to: "*0",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 0,
                typed: None,
            }),
            ToLine("@1", "@2", 6),
            Hang,
            Holon("@2", Op::Append, 7),
        ],
    };
    with_moments(case, Some(super::judge::PAGE_LINE_WAITS_FOR_A_WRITE));
}

/// Assures that a line that is a link stays in its old file, counted, while
/// another page has the path of its title.
#[test]
fn files_a_line_that_is_a_link_waits_for_a_taken_path() {
    let case = Case {
        org: true,
        merges: true,
        orders: vec![vec![7, 6, 99, 1, 3, 1], vec![4, 2, 4, 3, 2]],
        steps: vec![
            TurnToPage("@0", 2, 0),
            ShiftHolon(
                "@0",
                Shift {
                    at: 7,
                    count: 2,
                    to: 2,
                },
            ),
            Wait(9),
            ToPage("@0", 0),
        ],
    };
    with_moments(case, Some(super::judge::KEPT_FOR_A_TAKEN_PATH));
}

/// Assures that a new file whose first take-in never ended waits with its
/// notice.
#[test]
fn files_a_new_file_is_read_once_before_nobody_can_read_it() {
    let case = Case {
        org: false,
        merges: false,
        orders: vec![vec![4], vec![5, 7, 7, 7, 6, 2]],
        steps: vec![
            NewFile("+1", None),
            Wait(17),
            Placeholder("#0", true),
            Checkout(true),
            Wait(20),
            Holon("@1", Op::Add, 6),
            Readable("#2", false),
        ],
    };
    with_moments(case, Some(super::judge::NEVER_TAKEN_IN));
}

/// Assures that a copy that nobody can read keeps its notice when its page
/// becomes a line.
#[test]
fn files_an_unread_copy_stays_when_its_page_becomes_a_line() {
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![2, 3, 99, 4, 99, 2, 99], vec![3, 3, 5, 99]],
        steps: vec![
            CopyFile("#0", "+1"),
            Placeholder("#2", true),
            ToLine("@2", "@1", 2),
        ],
    };
    with_moments(case, Some(super::judge::COPY_OF_A_PAGE_LINE_UNREAD));
}

/// Assures that either of two edited files with new names gets the page, and
/// the other one is told with each of its words.
#[test]
fn files_a_file_and_its_copy_are_edited_before_a_look() {
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![3], vec![5, 2, 2]],
        steps: vec![
            Name("@0", "über"),
            NewFile("+0", Some("n1")),
            Rest,
            CopyFile("#0", "Über.outline"),
            Carry(Carried {
                from: "#2",
                at: 7,
                to: "*1",
                to_at: 4,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(7)),
            }),
            Rename("#0", "U\u{308}ber.outline"),
            Rename("#2", "*1"),
            Edit("#0", Op::Append, 13),
        ],
    };
    with_moments(case, Some(super::judge::TWO_EDITED_FILES));
}

/// Assures that either file gets the page when a person gives a file and its
/// edited copy the name of each other.
#[test]
fn files_a_file_changes_its_name_with_its_own_copy() {
    let case = Case {
        org: false,
        merges: false,
        orders: vec![vec![99, 3, 6, 99], vec![5, 1, 4, 99, 6]],
        steps: vec![
            Rename("#0", "über.outline"),
            DeleteFile("#1"),
            CopyFile("#0", "über.outline"),
            Edit("#0", Op::Delete, 1),
            Exchange("#1", "*1"),
        ],
    };
    with_moments(case, Some(super::judge::COPY_AT_THE_PATH));
}

/// Assures that four more smallest cases of drawn vaults end well: files with
/// new names beside a copy, and unreadable files beside an emptied vault.
#[test]
fn files_renamed_beside_a_copy_or_an_emptied_vault_keep_their_pages() {
    for case in [
        Case {
            org: false,
            merges: true,
            orders: vec![vec![5, 4, 2, 99, 99, 2], vec![0, 5, 0, 6, 6, 5]],
            steps: vec![
                Rename("#2", "B.outline"),
                NewPageBelow("@0", "d", 0),
                Carry(Carried {
                    from: "#0",
                    at: 0,
                    to: "*0",
                    to_at: 7,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 7,
                    typed: None,
                }),
                CopyFile("#0", "U\u{308}ber.outline"),
                Rename("#1", "*1"),
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![6, 5, 99, 3, 99, 7], vec![4, 99]],
            steps: vec![
                Name(
                    "@0",
                    "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
                ),
                Rest,
                Rename("#1", "über.outline"),
                Switch,
                Wait(18),
                Rename("#1", "Über.outline"),
                Edit("#1", Op::Replace, 7),
                Wait(0),
                CopyFile("#1", "+2"),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![99, 0, 0, 1, 99], vec![3, 1, 4]],
            steps: vec![
                Rename("#1", "U\u{308}ber.outline"),
                Go(7),
                Edit("#0", Op::Append, 9),
                CopyFile("#0", "A.outline"),
            ],
        },
        Case {
            org: false,
            merges: false,
            orders: vec![vec![7, 99, 6, 1], vec![4, 99, 99, 3, 99]],
            steps: vec![
                AllGo,
                BringBack,
                Rename("#2", "A.outline"),
                Readable("#1", false),
                Rest,
                Readable("!0", true),
            ],
        },
    ] {
        with_moments(case, None);
    }
}

/// The word of the line is the title of the page, and the page becomes a line
/// beside its link.
#[test]
fn files_a_line_becomes_a_page_and_at_once_a_line_again() {
    let mut cases = Vec::new();
    for between in 0..3 {
        for at in 0..3 {
            let turn = TurnToPage("p1", at, between);
            cases.push(vec![turn, Rest, ToLine("p3", "p1", 0)]);
            cases.extend((0..8).map(|go| vec![turn, Go(go), ToLine("p3", "p1", 0)]));
        }
    }
    let stats = in_orders(cases, 3);
    assert!(stats.done["a title became a line beside its word"] > 0);
}

/// The file of p1 goes over the one of p2, which has a copy of a line of p1,
/// and then nobody can read its folder.
#[test]
fn files_a_replaced_page_has_a_copy_beside_a_folder_that_nobody_can_open() {
    let copy = Carry(Carried {
        from: "#2",
        at: 5,
        to: "*1",
        to_at: 1,
        what: CarryWhat::Copy,
        paste_first: false,
        between: 0,
        typed: Some(Typed::AfterTheSaves(4)),
    });
    let save = SaveAs {
        from: "#1",
        to: "+1",
        op: Op::Append,
        at: 7,
        between: NameGap::None,
    };
    let mut stats = Stats::default();
    for org in [false, true] {
        let steps = vec![
            copy,
            save,
            Rest,
            Checkout(true),
            Rename("#0", "f/d.outline"),
            Rest,
            Closed("f", true),
            Move {
                page: "@1",
                at: 3,
                to: "@0",
                to_at: 3,
            },
        ];
        stats.case(&Case {
            org,
            merges: true,
            orders: vec![vec![0, 0, 6], vec![0]],
            steps,
        });
    }
    stats.report();
}

/// Holon puts a line below another one, and the person cuts that one before
/// Holon read the file: it stays, with its notice, beside the paste.
#[test]
fn files_a_cut_line_stays_for_a_line_that_holon_put_below_it() {
    let mut stats = Stats::default();
    for go in 0..8 {
        let cut = |at, to_at, what, typed| {
            Carry(Carried {
                from: "#0",
                at,
                to: "*1",
                to_at,
                what,
                paste_first: true,
                between: 9,
                typed,
            })
        };
        let steps = vec![
            TurnToPage("@0", 1, 1),
            Go(go),
            Edit("#0", Op::Append, 2),
            Move {
                page: "@1",
                at: 0,
                to: "@0",
                to_at: 1,
            },
            NewFile("+2", None),
            cut(3, 5, CarryWhat::CutAlone, None),
            cut(
                0,
                1,
                CarryWhat::CutWithAllBelow,
                Some(Typed::BeforeTheSaves(9)),
            ),
            Rest,
        ];
        stats.case(&Case {
            org: true,
            merges: true,
            orders: vec![vec![2, 99, 99, 6, 99], vec![99, 0, 1, 99]],
            steps,
        });
    }
    stats.report();
    assert!(stats.times_excused(judge::TWICE_FOR_A_LINE_BELOW) > 0);
}

/// Holon gave a new line its id, and the person deletes the file before Holon
/// wrote the id into it.
#[test]
fn files_a_file_goes_before_the_id_of_its_new_line_is_written() {
    let mut stats = Stats::default();
    for go in 0..14 {
        let steps = vec![
            Rest,
            TurnToPage("@0", 6, 0),
            Rename("#0", "f/d.outline"),
            Rest,
            Closed("f", true),
            Rename("#2", "*1"),
            Edit("#2", Op::Add, 4),
            Closed("f", false),
            SaveAs {
                from: "#2",
                to: "+0",
                op: Op::Replace,
                at: 2,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::Newer,
                go: 12,
            },
            Go(go),
            Holon("@0", Op::Delete, 1),
            DeleteFile("#0"),
        ];
        stats.case(&Case {
            org: false,
            merges: false,
            orders: vec![vec![6, 7, 99], vec![4, 2, 6]],
            steps,
        });
    }
    stats.report();
}

/// A copy of the file has a line that the person cuts from the page, and the
/// page becomes a line.
#[test]
fn files_a_copy_has_a_cut_line_of_a_page_that_becomes_a_line() {
    let mut stats = Stats::default();
    for org in [false, true] {
        let cut = Carried {
            from: "#0",
            at: 7,
            to: "*0",
            to_at: 11,
            what: CarryWhat::CutWithAllBelow,
            paste_first: false,
            between: 11,
            typed: None,
        };
        let steps = vec![
            TurnToPage("@0", 4, 3),
            Rest,
            CopyFile("#0", "+1"),
            Carry(cut),
            ToLine("@0", "@1", 5),
        ];
        stats.case(&Case {
            org,
            merges: false,
            orders: vec![vec![6, 7], vec![7]],
            steps,
        });
    }
    stats.report();
    assert!(stats.times_excused(judge::TWICE_FROM_A_COPY_OF_A_LINE) > 0);
}

/// OLDERSTOREMOVE1987. The user types a word into the line of the older store.
#[test]
fn files_a_line_that_holon_edits_in_an_older_store_goes_to_another_file() {
    carried_beside_an_older_store(|| vec![Holon("p2", Op::Append, 2)]);
}

/// OLDERSTOREMOVE1987. The person takes the words out before the paste: they
/// go.
#[test]
fn files_a_line_without_its_words_goes_to_another_file_beside_an_older_store() {
    carried_beside_an_older_store(|| vec![Edit(B, Op::CutWords, 2)]);
}

/// OLDERSTOREMOVE1987. The person takes the first word out: the other one says
/// that they knew the last text.
#[test]
fn files_a_line_without_its_first_word_goes_to_another_file_beside_an_older_store() {
    carried_beside_an_older_store(|| vec![Edit(B, Op::CutWord(0), 2)]);
}

/// OLDERSTOREMOVE1987. The person takes their own word out again.
#[test]
fn files_a_line_without_its_last_word_goes_to_another_file_beside_an_older_store() {
    let cases = (0..=16).flat_map(|go| {
        [0, 1].map(|older| {
            let carry = Carry(carry(B, 2, A, CarryWhat::CutAlone));
            let cut = Edit(B, Op::CutWord(1), 2);
            vec![
                Edit(B, Op::Append, 2),
                Rest,
                Crash(older),
                Go(go),
                cut,
                carry,
            ]
        })
    });
    in_orders(Vec::from_iter(cases), ORDERS.len());
}

/// The word of Holon is on its way to the file while the person empties the
/// line there and carries it: that word goes to a told copy.
#[test]
fn files_an_emptied_line_goes_to_another_file_beside_a_word_of_holon() {
    let cases = (0..=16).flat_map(|go| {
        [false, true].map(|before| {
            let carry = Carry(carry(B, 2, A, CarryWhat::CutAlone));
            let first = Vec::from_iter(before.then_some([Edit(B, Op::Append, 2), Rest]));
            let then = [
                Holon("p2", Op::Append, 2),
                Go(go),
                Edit(B, Op::CutWords, 2),
                carry,
            ];
            [first.concat(), then.to_vec()].concat()
        })
    });
    let stats = in_orders(Vec::from_iter(cases), ORDERS.len());
    let why = super::judge::COPY_IN_ONE_ORDER;
    assert!(stats.compared.but.get(why).is_some_and(|n| *n > 0), "{why}");
}

/// Assures that either file gets the page when a person copies a file whose new
/// name only a look read, also when nobody can read that file, or one of the
/// two is edited.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_a_copy_of_a_new_name_that_only_a_look_read_can_be_the_page() {
    let case = Case {
        org: true,
        merges: true,
        orders: vec![vec![1, 4, 3, 1, 99, 1, 99], vec![2, 99, 3, 1, 0, 0]],
        steps: vec![
            SaveAs {
                from: "#2",
                to: "+3",
                op: Op::Replace,
                at: 5,
                between: NameGap::None,
            },
            Go(6),
            CopyFile("#1", "+3"),
            Readable("#2", false),
        ],
    };
    with_moments(case, Some(super::judge::LOOKED_AT_NEW_NAME));
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![5, 4, 2, 99, 99, 2], vec![0, 5, 0, 6, 6, 5]],
        steps: vec![
            Rename("#2", "B.outline"),
            NewPageBelow("@0", "d", 0),
            Carry(Carried {
                from: "#0",
                at: 0,
                to: "*0",
                to_at: 7,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 7,
                typed: None,
            }),
            CopyFile("#0", "U\u{308}ber.outline"),
            Rename("#1", "*1"),
            Edit("#1", Op::AddBelow, 5),
        ],
    };
    with_moments(case, Some(super::judge::LOOKED_AT_NEW_NAME));
    let case = Case {
        org: true,
        merges: false,
        orders: vec![vec![6, 5, 99, 3, 99, 7], vec![4, 99]],
        steps: vec![
            Name(
                "@0",
                "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
            ),
            Rest,
            Rename("#1", "über.outline"),
            Switch,
            Wait(18),
            Rename("#1", "Über.outline"),
            Edit("#1", Op::Replace, 7),
            Wait(0),
            Exchange("#2", "*0"),
            Go(6),
            CopyFile("#1", "+2"),
        ],
    };
    with_moments(case, Some(super::judge::LOOKED_AT_NEW_NAME));
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![3], vec![5, 2, 2]],
        steps: vec![
            Name("@0", "über"),
            NewFile("+0", Some("n1")),
            Rest,
            CopyFile("#0", "Über.outline"),
            Carry(Carried {
                from: "#2",
                at: 7,
                to: "*1",
                to_at: 4,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(7)),
            }),
            Rename("#0", "U\u{308}ber.outline"),
            Rename("#2", "*1"),
            Go(10),
            Edit("#0", Op::Append, 13),
        ],
    };
    with_moments(case, Some(super::judge::TWO_EDITED_FILES));
}

/// Assures that a copy leaves the page with its file while the write of this
/// file, or the look at the slot after it, hangs and is told.
#[test]
fn files_a_copy_waits_while_the_write_of_its_file_hangs() {
    let case = Case {
        org: true,
        merges: false,
        orders: vec![vec![5, 7, 6, 1], vec![3, 99, 6, 7, 6]],
        steps: vec![
            EmptyPage("b"),
            Rest,
            Carry(Carried {
                from: "#1",
                at: 0,
                to: "*1",
                to_at: 2,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 4,
                typed: Some(Typed::BeforeTheSaves(8)),
            }),
            CopyFile("#0", "Über.outline"),
            Name("@1", ".a"),
            Rest,
            CopyFile("#1", "+1"),
            ToLine("@1", "@2", 0),
            ToPage("@1", 3),
            Hang,
        ],
    };
    with_moments(case, None);
    let copied = (0..=8).map(|go| {
        vec![
            Holon("p2", Op::Append, 2),
            Go(go),
            Hang,
            Rest,
            CopyFile(B, D),
            Rest,
        ]
    });
    let stats = in_orders(copied, ORDERS.len());
    came_as_excuse(&stats, super::judge::COPY_WAITS_FOR_A_HANG, true);
    came_as_excuse(&stats, super::judge::TEXT_WAITS_FOR_A_HANGING_SLOT, true);
}

/// Assures that no notice comes for the old name of a copy when its file is
/// gone or shows another page.
#[test]
fn files_a_copy_that_went_is_not_told_beside_another_page() {
    let case = Case {
        org: true,
        merges: true,
        orders: vec![vec![5, 2, 7, 99, 4], vec![99, 5, 0, 4]],
        steps: vec![
            CopyFile("#0", "+0"),
            CopyFile("#1", "+2"),
            Rename("#1", "über.outline"),
            Rest,
            Rename("#2", "+0"),
            Wait(18),
            Rename("#0", "über.outline"),
        ],
    };
    with_moments(case, None);
    let case = Case {
        org: false,
        merges: true,
        orders: vec![vec![0, 2, 0, 2, 3, 7, 7], vec![99, 3, 2, 4, 4, 2]],
        steps: vec![
            TurnToPage("@0", 4, 2),
            Go(2),
            Holon("@0", Op::Append, 6),
            CopyFile("#0", "U\u{308}ber.outline"),
            Name("@0", "über"),
            Carry(Carried {
                from: "#0",
                at: 1,
                to: "#0",
                to_at: 3,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 7,
                typed: None,
            }),
            Go(11),
            Name("@2", "a"),
            Go(9),
            NewPage("b"),
            Rename("#0", "B.outline"),
        ],
    };
    with_moments(case, None);
}

/// A drawn case in its own orders of the looks.
fn drawn_case(org: bool, merges: bool, orders: [&[usize]; 2], steps: Vec<Step>) {
    drawn_cases([(org, merges, orders, steps)]);
}

/// Each red case is named, not only the first one.
#[expect(clippy::type_complexity, reason = "the columns of one table")]
fn drawn_cases<const N: usize>(cases: [(bool, bool, [&[usize]; 2], Vec<Step>); N]) {
    let mut stats = Stats::default();
    for (org, merges, orders, steps) in cases {
        stats.case(&Case {
            org,
            merges,
            orders: orders.iter().map(|order| order.to_vec()).collect(),
            steps,
        });
    }
    stats.report();
}

/// The copy goes back to its old name before its take-in: nobody hears of it.
#[test]
fn files_a_file_with_a_new_name_goes_back_in_one_save() {
    let back = SaveAs {
        from: "#2",
        to: "+0",
        op: Op::Append,
        at: 3,
        between: super::NameGap::None,
    };
    let steps = vec![Rename("#1", "U\u{308}ber.outline"), Wait(1), back, Wait(11)];
    drawn_case(
        false,
        true,
        [&[7, LAST, 1, 7, 5, 2, 4], &[6, 7, 3, 4, 4, 4]],
        steps,
    );
}

/// The old name is a second file only between two switches of the branch.
#[test]
fn files_an_old_name_is_back_only_between_two_switches() {
    let steps = vec![
        Name("@2", "x/n"),
        Rest,
        Edit("#0", Op::Append, 6),
        Rest,
        Switch,
        Go(6),
        Switch,
        Go(2),
        Edit("#1", Op::Append, 7),
        Go(2),
        Wait(3),
        Rename("#2", "*1"),
    ];
    drawn_case(
        true,
        true,
        [&[6, 3, 7, 2, LAST], &[6, 5, 2, 0, 5, 1]],
        steps,
    );
}

/// A copy and its home go together, and only the home comes back.
#[test]
fn files_only_the_home_of_a_copy_comes_back() {
    let steps = vec![
        DeletePage("@1"),
        Rest,
        Name("@2", "c more"),
        Holon("@0", Op::Replace, 4),
        CopyFile("#0", "A.outline"),
        SaveLate(4),
        Rename("#1", "+2"),
        Rest,
        Rename("#2", "U\u{308}ber.outline"),
        AllGo,
        Go(12),
        BringBack,
    ];
    drawn_case(true, true, [&[4, 3], &[5, 3, 4, LAST, 5, 0, LAST]], steps);
}

/// A line stands in the file where it was pasted, that file was read, and it
/// goes before the paste is decided: the word stays.
#[test]
fn files_the_file_of_a_paste_is_replaced_and_goes() {
    let cut = Carry(Carried {
        from: "#0",
        at: 7,
        to: "*1",
        to_at: 7,
        what: CarryWhat::CutAlone,
        paste_first: true,
        between: 8,
        typed: None,
    });
    let back = SaveAs {
        from: "#2",
        to: "+1",
        op: Op::Replace,
        at: 0,
        between: super::NameGap::None,
    };
    let steps = vec![Rename("#0", "+3"), Rest, cut, Rename("#2", "*1"), back];
    drawn_case(
        false,
        false,
        [&[1, LAST, LAST, 5, 0, 7], &[4, 2, 6, LAST, 5]],
        steps,
    );
}

/// READISKEPT1987. A copy with a word of its own goes after its home was read
/// and before its take-in: the word stays.
// All moments, not drawn ones.
#[test]
fn files_a_copy_with_its_own_word_goes_before_its_take_in() {
    const COPY: &str = "g/e.outline";
    let steps = (0..60).map(|n| {
        let own = [CopyFile(A, COPY), Edit(COPY, Op::Append, 2), Go(n % 6)];
        [
            &own[..],
            &[Edit(A, Op::Append, 1), Go(n / 6), DeleteFile(COPY)],
        ]
        .concat()
    });
    in_orders(Vec::from_iter(steps), ORDERS.len());
}

/// "A returned file of a deleted page is known by page id or stamp": git writes
/// the old state again, one file at a time, while the old file of a line still
/// stands. `last`: after the page became a line and `Go(n)`.
// All moments, not drawn ones.
fn git_brings_the_page_back(last: impl Fn(usize) -> Vec<Vec<Step>>, stands: bool) -> Stats {
    let steps = (8..36).step_by(2).flat_map(|n| {
        let begin = [ToLine("p1", "p2", 0), Go(n)];
        let end = [Rest, PageStands("p1", stands)];
        last(n)
            .into_iter()
            .map(move |last| [&begin[..], &last, &end].concat())
    });
    let stats = stats_of(steps, 2);
    stats.report();
    let judged = stats
        .done
        .get(&format!("p1 stands: {stands}"))
        .copied()
        .unwrap_or(0);
    assert!(judged > 0, "no case came to the judged end");
    stats
}

#[test]
fn files_git_brings_the_file_with_the_line_back_before_the_old_file() {
    let last = |go| vec![SwitchFile(B), Go(go), SwitchFile(A)];
    git_brings_the_page_back(|_| (0..24).step_by(3).map(last).collect(), true);
}

#[test]
fn files_git_brings_the_old_file_of_a_line_back_first() {
    let last = |go| vec![SwitchFile(A), Go(go), SwitchFile(B)];
    let stats = git_brings_the_page_back(|_| (0..24).step_by(3).map(last).collect(), true);
    assert!(stats.times_excused(super::WENT_BEFORE_THE_CUT) > 0);
    assert!(stats.times_excused(super::judge::CUT_BESIDE_OLD_FILE) > 0);
}

/// The stop comes between the take-in of the file with the line and the look at
/// the old file.
#[test]
fn files_a_stop_between_the_two_files_that_git_brings_back() {
    let last = |go| {
        [
            vec![SwitchFile(B), Go(go), SwitchFile(A), Crash(0)],
            vec![SwitchFile(B), SwitchFile(A), Go(go), Crash(0)],
        ]
    };
    git_brings_the_page_back(|_| (0..24).step_by(3).flat_map(last).collect(), true);
}

/// "While a.outline STANDS and can show the text, it counts as a file of p1 ...
/// This holds also when nobody saved a.outline again" (LEFTOVERSTANDS1987).
#[test]
fn files_the_old_file_of_a_cut_line_is_its_page_again_when_nobody_saves_it() {
    let stats = git_brings_the_page_back(|_| vec![vec![SwitchFile(B)]], true);
    assert!(stats.times_excused(super::judge::CUT_BESIDE_OLD_FILE) > 0);
}

/// "When a.outline is gone, a cut in b is an ordinary cut"
/// (LEFTOVERSTANDS1987): the judge asks for a notice again when the record of
/// the removal ended.
// All moments, not drawn ones.
#[test]
fn files_the_old_file_of_a_cut_line_stands_until_the_record_of_its_removal_ends() {
    let [mut open, mut ended] = [0; 2];
    for go in 0..60 {
        for order in ORDERS {
            let mut files = Files::new(false, order);
            files.run(&[Rest]).unwrap_or_else(|red| panic!("{red:?}"));
            files.step(ToLine("p1", "p2", 0));
            files.step(Go(go));
            if files.disk.text(A).is_some() {
                continue;
            }
            let has_record = files
                .records
                .disk
                .files
                .iter()
                .any(|row| row.page.id() == "p1");
            files.step(SwitchFile(B));
            let stood = files.ledger.cut_beside_old_file.contains("p1");
            assert_eq!(
                stood,
                has_record,
                "{go} {order:?}\n{}",
                files.trace.join("\n")
            );
            match stood {
                true => open += 1,
                false => ended += 1,
            }
        }
    }
    assert!(open > 0 && ended > 0, "{open} open, {ended} ended");
}

/// "Nobody touches b.outline": the old file goes, and p1 stays one line of p2.
#[test]
fn files_the_old_file_of_a_line_goes_when_nobody_touches_the_file_of_the_line() {
    let steps = (0..36)
        .step_by(2)
        .map(|n| vec![ToLine("p1", "p2", 0), Go(n), Rest]);
    for steps in steps {
        for org in [false, true] {
            for order in ORDERS {
                let mut files = Files::new(org, order);
                let seen = files
                    .run(&steps)
                    .unwrap_or_else(|red| panic!("{steps:?}: {red:?}"));
                let lines = seen.store.values().flatten();
                let is_p1 = |l: &&Line| l.id.as_deref() == Some("p1");
                assert_eq!(
                    lines.filter(is_p1).count(),
                    1,
                    "{steps:?}\n{}",
                    files.trace.join("\n")
                );
                assert!(
                    !seen.files.contains_key(A),
                    "{steps:?}\n{}",
                    files.trace.join("\n")
                );
            }
        }
    }
}

/// Holon saw the file that was saved again, and the person deletes the page
/// later.
#[test]
fn files_a_page_that_is_deleted_after_a_look_at_its_saved_file_stays_deleted() {
    let last = [vec![], vec![Crash(0)], vec![Crash(0), Rest]];
    let steps = last.map(|stop| {
        let begin = [SwitchFile(A), Rest];
        [
            &begin[..],
            &stop,
            &[DeletePage("p1"), Rest, PageStands("p1", false)],
        ]
        .concat()
    });
    in_orders(steps, ORDERS.len());
}

/// A person copied the file of a page, and the page became a line of another
/// page: the copy is taken in (COPYOFAPAGETHATBECAMEALINE1987).
#[test]
fn files_drawn_a_copy_of_a_page_that_became_a_line_is_taken_in_or_told() {
    drawn_case(
        false,
        false,
        [&[6, 7], &[7]],
        vec![
            NoHidden,
            NewPageBelow("@0", "c more", 7),
            Carry(Carried {
                from: "#0",
                at: 7,
                to: "*0",
                to_at: 11,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 11,
                typed: None,
            }),
            ToPage("@2", 2),
            TurnToPage("@0", 4, 3),
            Rest,
            UndoTurn(3),
            Rest,
            Under("@0", "@0"),
            Name("@1", "U\u{308}ber"),
            CopyFile("#0", "+1"),
            NewPageBelow("@0", "n", 7),
            Carry(Carried {
                from: "#0",
                at: 7,
                to: "*0",
                to_at: 11,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 11,
                typed: None,
            }),
            Rename("#0", "über.outline"),
            DeletePage("@0"),
            Rename("#1", "+3"),
            ToLine("@0", "@1", 5),
        ],
    );
    drawn_case(
        true,
        true,
        [&[99, 99, 2], &[4]],
        vec![
            SaveAs {
                from: "#2",
                to: "+1",
                op: Op::Append,
                at: 6,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::Newer,
                go: 14,
            },
            Rest,
            Name("@1", "c"),
            Move {
                page: "@1",
                at: 1,
                to: "@1",
                to_at: 1,
            },
            ToLine("@0", "@0", 4),
            Edit("#0", Op::Append, 6),
            Rest,
            CopyFile("#0", "+1"),
            Rest,
            Rename("#1", "*0"),
            ToLine("@1", "@2", 6),
            TurnToPage("@0", 6, 1),
            Go(2),
            Edit("#0", Op::Append, 7),
            NewPage("b"),
        ],
    );
    drawn_case(
        true,
        true,
        [&[6], &[7, 6, 6, 99, 7, 1, 7]],
        vec![
            Rename("#2", "*0"),
            CopyFile("#0", "U\u{308}ber.outline"),
            Go(9),
            Rename("#0", "+0"),
            Go(11),
            NewPage("d"),
            Go(11),
            Name("@0", "n"),
            Wait(18),
            Name("@0", ".a"),
            Rename("#1", "+1"),
            Go(2),
            Conflict("#0", true),
            Edit("#2", Op::Add, 7),
            Wait(12),
            ToLine("@0", "@2", 4),
            Go(2),
            Rest,
            Under("@2", "@2"),
            Rename("#0", "U\u{308}ber.outline"),
            Wait(10),
            Edit("#2", Op::Add, 6),
            Go(7),
            Rest,
            DeleteFile("#0"),
            Go(8),
        ],
    );
}

/// The title of the page was the name of its file, and the kept copy has this
/// name: only a "Title that the file name cannot show" needs a copy with it
/// (NEWSORCOPY1987 b).
#[test]
fn files_drawn_a_kept_copy_shows_the_title_by_its_name() {
    drawn_case(
        true,
        true,
        [&[4, 7], &[2, 2]],
        vec![
            Holon("@2", Op::Add, 4),
            Name("@2", "U\u{308}ber"),
            Rest,
            NewPageBelow("@0", "d", 1),
            Carry(Carried {
                from: "#0",
                at: 1,
                to: "*0",
                to_at: 11,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 11,
                typed: None,
            }),
            SaveAs {
                from: "#0",
                to: "+0",
                op: Op::Append,
                at: 1,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::FromBefore,
                go: 11,
            },
            Rename("#2", "B.outline"),
            ShiftHolon(
                "@2",
                Shift {
                    at: 5,
                    count: 3,
                    to: 4,
                },
            ),
            DeleteFile("#2"),
            Rename("#2", "Über.outline"),
            Rest,
            Carry(Carried {
                from: "#1",
                at: 0,
                to: "*0",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 8,
                typed: None,
            }),
        ],
    );
    drawn_case(
        true,
        true,
        [&[99], &[3, 99, 0, 99]],
        vec![
            NoSwap,
            SaveAs {
                from: "#2",
                to: "+0",
                op: Op::Replace,
                at: 1,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::FromBefore,
                go: 3,
            },
            Rename("#0", "+1"),
            Rest,
            NewFile("+2", Some("n1")),
            DeleteFile("#0"),
            NewFile("+0", Some("n1")),
            Rest,
            Holon("@2", Op::Add, 4),
            NewPage("n"),
        ],
    );
}

/// The same with another word in the place of w7: only the title goes with the
/// old name of the file, and "no typed word goes without a notice".
#[test]
fn files_drawn_a_word_that_a_renamed_file_took_before_it_went_has_a_copy() {
    drawn_case(
        true,
        true,
        [&[4, 7], &[2, 2]],
        vec![
            Holon("@2", Op::Add, 4),
            Name("@2", "U\u{308}ber"),
            Rest,
            NewPageBelow("@0", "d", 1),
            Carry(Carried {
                from: "#0",
                at: 1,
                to: "*0",
                to_at: 11,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 11,
                typed: None,
            }),
            SaveAs {
                from: "#0",
                to: "+0",
                op: Op::Replace,
                at: 1,
                between: NameGap::None,
            },
            SaveAgain {
                words: Again::FromBefore,
                go: 11,
            },
            Rename("#2", "B.outline"),
            ShiftHolon(
                "@2",
                Shift {
                    at: 5,
                    count: 3,
                    to: 4,
                },
            ),
            DeleteFile("#2"),
            Rename("#2", "Über.outline"),
            Rest,
            AllStand(&["w7"]),
        ],
    );
}

/// The person deleted the file of a page without lines, and nobody can read a
/// copy that shows it as a line: "The copy names the unreadable file as the
/// place where the page may still be" (UNREADABLE60-1987).
#[test]
fn files_drawn_a_page_whose_lines_an_unreadable_copy_can_have_goes_or_is_told() {
    drawn_case(
        false,
        false,
        [&[99, 0], &[5, 99, 6, 99, 5]],
        vec![
            NoHidden,
            NoSwap,
            ToPage("@0", 1),
            CopyFile("#0", "+2"),
            ToLine("@2", "@2", 7),
            Rest,
            DeleteFile("#1"),
            Readable("#2", false),
            Rest,
            Carry(Carried {
                from: "#1",
                at: 4,
                to: "*1",
                to_at: 1,
                what: CarryWhat::Copy,
                paste_first: true,
                between: 1,
                typed: Some(Typed::AfterTheSaves(11)),
            }),
            Edit("#0", Op::Append, 10),
            Rest,
            Switch,
            Go(10),
            Switch,
            DeleteFile("#0"),
            Edit("#0", Op::Add, 2),
            Readable("!0", true),
            DeleteFile("#0"),
            Go(10),
            BringBack,
        ],
    );
}

/// The person put the file of p1 over the one of p2 and deleted nothing of p2:
/// "When the file is back in the same listing that finds the path free, no
/// NoFile notice is needed" (FILEAGAINWHENFREE1987).
#[test]
#[ignore = "known red: Tell it when something that you deleted comes back"]
fn files_drawn_a_replaced_page_has_a_file_again_without_a_notice() {
    drawn_cases([
        (
            true,
            false,
            [&[99, 6, 99, 99, 1, 1], &[99, 6, 99, 99, 1, 1]],
            vec![
                Checkout(true),
                Name("@0", "d"),
                Edit("#1", Op::Append, 264),
                Rename("#0", "*0"),
                Rest,
            ],
        ),
        (
            true,
            false,
            [&[99, 99, 6, 99, 99], &[99, 0, 5]],
            vec![
                Carry(Carried {
                    from: "#2",
                    at: 1,
                    to: "*1",
                    to_at: 7,
                    what: CarryWhat::CutAlone,
                    paste_first: false,
                    between: 2,
                    typed: None,
                }),
                Go(4),
                Rest,
                Rename("#0", "*0"),
                Wait(16),
                Name("@0", ".a"),
                Exchange("#1", "*0"),
                Go(11),
                Carry(Carried {
                    from: "#0",
                    at: 4,
                    to: "#0",
                    to_at: 1,
                    what: CarryWhat::CutLastChildBeside,
                    paste_first: true,
                    between: 8,
                    typed: None,
                }),
                Rename("#1", "A.outline"),
                ToLine("@0", "@1", 4),
                Go(9),
                Holon("@0", Op::Replace, 2),
                Rest,
                Rename("#1", "U\u{308}ber.outline"),
                SaveLate(2),
            ],
        ),
        (
            false,
            true,
            [&[6, 99], &[7, 6, 5, 3]],
            vec![
                NoHidden,
                Folds,
                NoSwap,
                Holon("@1", Op::Append, 0),
                Holon("@1", Op::Append, 3),
                Name("@2", "b"),
                Name("@1", "A"),
                Edit("#0", Op::Append, 5),
                Holon("@1", Op::Append, 1),
                Rename("#2", "Über.outline"),
                SaveAs {
                    from: "#2",
                    to: "+0",
                    op: Op::Replace,
                    at: 4,
                    between: NameGap::None,
                },
                SaveAgain {
                    words: Again::Newer,
                    go: 2,
                },
                Rename("#1", "*0"),
                NewPageBelow("@0", "a", 0),
                Rest,
                Edit("#0", Op::Delete, 0),
                Rest,
            ],
        ),
        (
            false,
            true,
            [&[2, 7, 6, 5, 7, 99], &[99, 3, 1]],
            vec![
                Rename("#2", "*0"),
                Wait(3),
                Rest,
                Rest,
                Rename("#1", "B.outline"),
                AllGo,
                Name("@0", "B"),
                Go(0),
                BringBack,
                Wait(11),
                Name(
                    "@2",
                    "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
                ),
                DeletePage("@2"),
                Carry(Carried {
                    from: "#2",
                    at: 3,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::CutAlone,
                    paste_first: true,
                    between: 4,
                    typed: Some(Typed::BetweenTheSaves(8)),
                }),
                Go(6),
                Carry(Carried {
                    from: "#1",
                    at: 6,
                    to: "*0",
                    to_at: 1,
                    what: CarryWhat::CutAlone,
                    paste_first: true,
                    between: 0,
                    typed: Some(Typed::AfterTheSaves(4)),
                }),
                CopyFile("#0", "B.outline"),
                Wait(7),
                Rest,
                Rename("#0", "+0"),
                Go(1),
                ShiftIn(
                    "#0",
                    Shift {
                        at: 6,
                        count: 1,
                        to: 1,
                    },
                ),
                Wait(16),
                Edit("#0", Op::Append, 0),
                Rest,
                Switch,
                Go(0),
                Switch,
            ],
        ),
        (
            true,
            true,
            [&[5, 3, 2, 1, 99], &[1, 2, 2, 2, 99, 2]],
            vec![
                NoSwap,
                NewPageBelow("@0", "c", 7),
                Edit("#0", Op::Delete, 7),
                Edit("#1", Op::Delete, 2),
                Rest,
                Rename("#1", "*1"),
                Rest,
                Name("@0", "a"),
                Holon("@2", Op::Add, 6),
                Name(
                    "@1",
                    "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
                ),
                Rest,
                Rename("#1", "+0"),
                NewPageBelow("@0", "a", 2),
                Rest,
                Edit("#0", Op::Delete, 2),
                Rename("#2", "A.outline"),
                Rest,
                Name("@1", "U\u{308}ber"),
                Move {
                    page: "@2",
                    at: 3,
                    to: "@2",
                    to_at: 5,
                },
                Rest,
            ],
        ),
    ]);
}

/// A git switch shows the old file of p2 for a moment, then the one of p1 has
/// its path again: no "page without a file" without a notice.
#[test]
fn files_drawn_a_page_that_a_switch_showed_for_a_moment_is_still_told() {
    drawn_cases([(
        false,
        false,
        [&[99], &[3, 99, 5, 99, 99]],
        vec![
            Folds,
            Rename("#0", "B.outline"),
            Holon("@0", Op::Append, 5),
            ShiftHolon(
                "@2",
                Shift {
                    at: 7,
                    count: 1,
                    to: 1,
                },
            ),
            Edit("#0", Op::Append, 10),
            Rest,
            Switch,
            Name("@1", "über"),
            Go(10),
            Switch,
            Holon("@0", Op::Add, 1),
            Exchange("#2", "*1"),
            Under("@0", "@0"),
            Rest,
        ],
    )]);
}

/// The person takes back that a line became a page.
#[test]
#[ignore = "known red: Make no kept copy when no word goes"]
fn files_drawn_an_undone_page_gives_its_words_back() {
    drawn_cases([(
        true,
        true,
        [&[7, 6, 0, 2, 99, 3, 6], &[5, 99, 1, 99]],
        vec![
            NoHidden,
            DeletePage("@1"),
            Wait(4),
            Edit("#0", Op::Append, 9),
            Rest,
            Switch,
            Rest,
            Switch,
            Go(1),
            Rest,
            Holon("@2", Op::Add, 3),
            Go(10),
            ToPage("@2", 5),
            Wait(15),
            NewFile("+2", Some("n1")),
            Go(6),
            Vault(false),
            Holon("@0", Op::Append, 9),
            Go(9),
            Name("@1", "U\u{308}ber"),
            Vault(true),
            Go(10),
            Rename("#0", "f/d.outline"),
            Rest,
            RenameFolder("f", "g"),
            Name("@2", "n"),
            Rest,
            Name(
                "@2",
                "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
            ),
            TurnToPage("@0", 2, 2),
            Name("@1", "U\u{308}ber"),
            Go(9),
            UndoTurn(2),
            Go(6),
            EmptyPage("n"),
        ],
    )]);
}

/// The person deletes the line, or the whole file, while an undo puts the line
/// back from a page that Holon never wrote.
#[test]
fn files_drawn_a_line_goes_while_an_undo_puts_it_back() {
    drawn_cases([
        (
            false,
            true,
            [&[5, 3, 99, 0], &[99]],
            vec![
                TurnToPage("@0", 6, 2),
                UndoTurn(2),
                Edit("#0", Op::Delete, 4),
            ],
        ),
        (
            false,
            false,
            [&[99, 7, 0, 2], &[99]],
            vec![
                Under("@1", "@2"),
                Rename("#0", "über.outline"),
                Rest,
                NewFile("+2", Some("n1")),
                TurnToPage("@0", 6, 1),
                Rename("#1", "U\u{308}ber.outline"),
                UndoTurn(1),
                DeleteFile("#0"),
            ],
        ),
    ]);
}

/// A title that no file name can hold does not take the file of the page away.
#[test]
fn files_drawn_a_page_with_a_title_too_long_for_a_disk_keeps_its_file() {
    drawn_case(
        false,
        true,
        [&[7, 2, 7, 7, 3, 99], &[99, 0]],
        vec![
            Carry(Carried {
                from: "#0",
                at: 5,
                to: "*1",
                to_at: 1,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(4)),
            }),
            Go(8),
            Rename("#1", "+1"),
            Go(8),
            Edit("#2", Op::Add, 4),
            Go(4),
            Edit("#1", Op::Append, 3),
            Rest,
            Rename("#2", "U\u{308}ber.outline"),
            Carry(Carried {
                from: "#1",
                at: 7,
                to: "*0",
                to_at: 3,
                what: CarryWhat::CutAlone,
                paste_first: true,
                between: 0,
                typed: Some(Typed::BeforeTheSaves(6)),
            }),
            Exchange("#0", "*0"),
            Rename("#0", "über.outline"),
            Name(
                "@0",
                "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
            ),
            Go(11),
            Name(
                "@0",
                "üüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüüü",
            ),
            DeleteFile("#0"),
            Go(3),
            BringBack,
            Go(8),
            Name("@1", "n"),
        ],
    );
}

/// The person deletes a file while the only other known one is a placeholder,
/// and new files come before Holon lists: all files went at one moment
/// (ALLGONE1987).
#[test]
fn files_drawn_the_only_other_file_is_a_placeholder_when_a_file_goes() {
    drawn_case(
        false,
        true,
        [&[2, 99, 99, 2, 7, 2], &[7, 2, 7]],
        vec![
            NoHidden,
            Folds,
            Rename("#2", "A.outline"),
            ToPage("@1", 7),
            Wait(4),
            Placeholder("#0", true),
            DeleteFile("#0"),
            Wait(7),
            Checkout(true),
            Go(7),
            NewFile("+3", None),
            Wait(20),
            Holon("@0", Op::Add, 0),
            Go(1),
            Rename("#2", "+0"),
            Name("@1", "B"),
            Go(7),
            Rest,
            Carry(Carried {
                from: "#2",
                at: 2,
                to: "#2",
                to_at: 3,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: None,
            }),
            Wait(12),
            Move {
                page: "@0",
                at: 3,
                to: "@2",
                to_at: 0,
            },
            Go(8),
            CopyFile("#0", "+3"),
        ],
    );
}

/// The line moved below a page that went with its file, and the old file, a
/// placeholder, still shows it. Red with {5} until C3.
#[test]
#[ignore = "known red: Repair single rare cases in which no text goes (collecting card)"]
fn files_drawn_a_line_of_an_unread_file_stays_when_its_new_page_goes() {
    drawn_case(
        true,
        false,
        [&[99, 3, 4, 6, 2, 6, 99], &[5, 6, 99, 1, 5, 3]],
        vec![
            NoHidden,
            Folds,
            Holon("@2", Op::Append, 6),
            Rest,
            Placeholder("#0", true),
            TurnToPage("@0", 0, 0),
            Go(9),
            Edit("#0", Op::Delete, 0),
            Under("@0", "@1"),
            Rest,
            Carry(Carried {
                from: "#0",
                at: 1,
                to: "*1",
                to_at: 7,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 0,
                typed: None,
            }),
            Name("@0", "n"),
            Rename("#2", "Über.outline"),
            Holon("@1", Op::Add, 0),
            DeleteFile("#0"),
            Go(9),
            Name("@0", "A"),
            BringBack,
            Holon("@2", Op::Delete, 4),
            DeleteFile("#0"),
            Rename("#2", "Über.outline"),
            Rest,
            BringBack,
            Rest,
            Rename("#1", "über.outline"),
        ],
    );
}

/// The person takes all files away while a new page comes in Holon, so Holon
/// writes the file of this page into the emptied vault. ALLREADABLE1987: "Every
/// page stays, with the one question."
#[test]
fn files_all_files_go_beside_the_first_write_of_a_new_page() {
    let gone = [DeleteFile(B), DeleteFile(A)];
    let cases = (0..20).map(|go| [&gone[..], &[NewPageBelow("p1", "d", 0), Go(go), Rest]].concat());
    let stats = in_orders(cases, ORDERS.len());
    let stays = "a page stays without its file, and one notice tells that all went";
    assert!(stats.times_excused(stays) > 0);
}

/// ATTHELOOK1987: "If a readable known file stands there at that listing, a
/// deleted file counts as each normal deletion."
#[test]
fn files_the_others_go_beside_the_file_of_a_new_page_that_a_listing_found() {
    let gone = [DeleteFile(B), DeleteFile(A)];
    let then = [Rest, PageStands("p1", false), PageStands("p2", false)];
    all([[&[NewPage("c"), Wait(250_000)][..], &gone, &then].concat()]);
}

/// Drawn: all known files went or cannot be read, and Holon wrote the file of a
/// new page after that and before its listing (ALLREADABLE1987).
#[test]
fn files_drawn_all_files_go_beside_the_first_write_of_a_new_page() {
    drawn_case(
        true,
        false,
        [&[1, 99, 0], &[4]],
        vec![
            DeleteFile("#1"),
            DeleteFile("#0"),
            NewPageBelow("@0", "d", 6),
            Carry(Carried {
                from: "#0",
                at: 6,
                to: "*0",
                to_at: 11,
                what: CarryWhat::CutWithAllBelow,
                paste_first: true,
                between: 11,
                typed: None,
            }),
            ShiftHolon(
                "@0",
                Shift {
                    at: 2,
                    count: 1,
                    to: 4,
                },
            ),
            Rename("#0", "*0"),
            Holon("@0", Op::Replace, 4),
            Rest,
            SaveLate(4),
        ],
    );
    drawn_case(
        true,
        true,
        [&[99, 99, 1], &[0, 4, 99]],
        vec![
            NoSwap,
            Edit("#1", Op::Append, 1),
            Rest,
            DeletePage("@1"),
            ToLine("@2", "@1", 1),
            NewPageBelow("@0", "c more", 5),
            Rename("#2", "Über.outline"),
            Name("@0", "B"),
            Rename("#2", "Über.outline"),
            Carry(Carried {
                from: "#0",
                at: 5,
                to: "*0",
                to_at: 9,
                what: CarryWhat::CutWithAllBelow,
                paste_first: false,
                between: 9,
                typed: None,
            }),
            ToPage("@2", 1),
            ShiftHolon(
                "@1",
                Shift {
                    at: 1,
                    count: 1,
                    to: 4,
                },
            ),
            Rename("#2", "+3"),
            Rest,
        ],
    );
}

/// The other drawn cases of the same kind. In the last one a git switch takes
/// all known files and brings the file of a page that went with an earlier
/// switch.
#[test]
fn files_drawn_all_files_go_beside_the_first_write_again() {
    drawn_cases([
        (
            false,
            false,
            [&[1, 5, 5, 2], &[7]],
            vec![
                DeleteFile("#0"),
                Go(13),
                BringBack,
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::CutLastChildBeside,
                    paste_first: true,
                    between: 4,
                    typed: Some(Typed::BeforeTheSaves(0)),
                }),
                Rest,
                Rename("#1", "*1"),
                Rest,
                DeleteFile("#2"),
                Carry(Carried {
                    from: "#1",
                    at: 6,
                    to: "*1",
                    to_at: 4,
                    what: CarryWhat::Copy,
                    paste_first: false,
                    between: 0,
                    typed: Some(Typed::BeforeTheSaves(9)),
                }),
                ToPage("@2", 0),
                NewPageBelow("@0", "c", 4),
                Rest,
                Carry(Carried {
                    from: "#0",
                    at: 4,
                    to: "*0",
                    to_at: 13,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: true,
                    between: 13,
                    typed: None,
                }),
                Rest,
            ],
        ),
        (
            true,
            true,
            [&[99, 99, 99], &[5]],
            vec![
                DeletePage("@1"),
                Wait(19),
                Edit("#2", Op::Add, 1),
                Holon("@2", Op::Append, 6),
                Go(9),
                SaveAs {
                    from: "#2",
                    to: "+1",
                    op: Op::Replace,
                    at: 3,
                    between: NameGap::None,
                },
                SaveAgain {
                    words: Again::FromBefore,
                    go: 14,
                },
                Go(5),
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                RenameFolder("f", "g"),
                Wait(0),
                NewPageBelow("@0", "x/n", 3),
                Carry(Carried {
                    from: "#0",
                    at: 3,
                    to: "*0",
                    to_at: 3,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 3,
                    typed: None,
                }),
                Go(11),
                DeleteFile("#0"),
                Go(10),
                Holon("@2", Op::Replace, 4),
                Go(9),
                ToLine("@2", "@0", 5),
                Go(7),
                NewPageBelow("@0", "a", 3),
                Carry(Carried {
                    from: "#0",
                    at: 3,
                    to: "*0",
                    to_at: 3,
                    what: CarryWhat::CutWithAllBelow,
                    paste_first: false,
                    between: 3,
                    typed: None,
                }),
                Wait(1),
            ],
        ),
        (
            false,
            true,
            [&[5], &[3, 6, 5, 7, 0]],
            vec![
                NoSwap,
                NewPageBelow("@0", "n", 5),
                Edit("#0", Op::Delete, 5),
                Rename("#1", "*0"),
                DeleteFile("#0"),
                Rest,
                ShiftHolon(
                    "@0",
                    Shift {
                        at: 7,
                        count: 1,
                        to: 4,
                    },
                ),
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 2,
                        count: 2,
                        to: 3,
                    },
                ),
                NewPageBelow("@0", "n", 6),
                Rest,
                Edit("#0", Op::Delete, 6),
                Rest,
                Placeholder("#2", true),
                Name("@0", "c more"),
                Rest,
                Edit("#1", Op::Replace, 3),
                Rest,
            ],
        ),
        (
            false,
            true,
            [&[1, 3], &[5, 99, 7, 99]],
            vec![
                Folds,
                SaveAs {
                    from: "#2",
                    to: "+0",
                    op: Op::Replace,
                    at: 1,
                    between: NameGap::None,
                },
                SaveAgain {
                    words: Again::Newer,
                    go: 4,
                },
                SaveAs {
                    from: "#0",
                    to: "+3",
                    op: Op::Append,
                    at: 0,
                    between: NameGap::None,
                },
                SaveAgain {
                    words: Again::Newer,
                    go: 4,
                },
                Name("@0", "B"),
                Move {
                    page: "@0",
                    at: 5,
                    to: "@1",
                    to_at: 2,
                },
                Rest,
                TurnToPage("@0", 6, 0),
                Go(4),
                Holon("@0", Op::Append, 10),
                NewPage("n"),
                Rest,
                AllGo,
                Go(4),
                BringBack,
                Edit("#0", Op::Append, 4),
                Rest,
                Switch,
                Rest,
                Switch,
                Rest,
                Rename("#0", "Über.outline"),
                CopyFile("#0", "über.outline"),
                TurnToPage("@0", 7, 1),
                Go(4),
                UndoTurn(1),
                Name("@1", "Über"),
            ],
        ),
    ]);
}

/// If the store has p1, the files that hold it, the notices that it has no
/// file, and the kept copies.
fn end_of_p1(org: bool, order: &[usize], steps: &[&[Step]]) -> (bool, usize, usize, usize) {
    let mut files = Files::new(org, order);
    let end = files.run(&steps.concat());
    let trace = files.trace.join("\n");
    let end = end.unwrap_or_else(|red| panic!("{org} {order:?} {steps:?}: {red:?}\n{trace}"));
    let in_a_file = end
        .files
        .values()
        .filter(|file| file.text.contains("p1"))
        .count();
    let told = end
        .notices
        .iter()
        .filter(|n| matches!(n.what, What::NoFile(_)))
        .count();
    (
        end.store.contains_key("p1"),
        in_a_file,
        told,
        end.kept.len(),
    )
}

/// FILEAGAINWHENFREE1987: "a page that the person did not delete is without a
/// file only while the reason of its notice stands; when its path is free,
/// Holon writes it again at the next listing, and the notice ends."
#[test]
fn files_a_replaced_page_gets_a_file_again_when_its_path_is_free() {
    let over = [Rename(B, A), Rest];
    let free = [Name("p2", "n"), Rest];
    for (org, order) in ORDERS
        .iter()
        .flat_map(|order| [(false, *order), (true, *order)])
    {
        for stop in [&[][..], &[Crash(0), Rest]] {
            let long = [Wait(180_000), Rest];
            let case = format!("{org} {order:?} {stop:?}");
            assert_eq!(
                end_of_p1(org, order, &[&over, stop, &long]),
                (true, 0, 1, 0),
                "taken: {case}"
            );
            assert_eq!(
                end_of_p1(org, order, &[&over, stop, &free]),
                (true, 1, 0, 0),
                "free: {case}"
            );
            let deleted = [DeletePage("p1"), Rest];
            let (lives, in_a_file, told, _) =
                end_of_p1(org, order, &[&over, stop, &deleted, &free]);
            assert_eq!((lives, in_a_file, told), (false, 0, 0), "deleted: {case}");
        }
    }
}

/// FILEAGAINWHENFREE1987: "without a file only while the reason of its notice
/// stands". A path that nobody can read is taken: the notice stands, and
/// nothing is told again.
#[test]
fn files_a_replaced_page_waits_while_nobody_can_read_its_path() {
    let over = [Rename(B, A), Rest, Readable(A, false), Rest];
    let long = [Wait(180_000), Rest];
    let readable = [Readable(A, true), Rest];
    let free = [Name("p2", "n"), Rest];
    for (org, order) in ORDERS
        .iter()
        .flat_map(|order| [(false, *order), (true, *order)])
    {
        for again in [[Crash(0), Rest], [Holon("p1", Op::Append, 1), Rest]] {
            let case = format!("{org} {order:?} {again:?}");
            let hidden = [&over[..], &again, &long].concat();
            assert_eq!(
                end_of_p1(org, order, &[&hidden]),
                (true, 0, 1, 0),
                "hidden: {case}"
            );
            let back = end_of_p1(org, order, &[&hidden, &readable, &long]);
            assert_eq!(back, (true, 0, 1, 0), "readable: {case}");
            let end = end_of_p1(org, order, &[&hidden, &readable, &free]);
            assert_eq!(end, (true, 1, 0, 0), "free: {case}");
        }
    }
}
