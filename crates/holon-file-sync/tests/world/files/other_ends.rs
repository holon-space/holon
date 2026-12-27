//! Cases of which two orders of the looks had other ends.

use super::CarryWhat::*;
use super::Op::*;
use super::Step::BringBack;
use super::Step::*;
use super::Typed::*;
use super::check::Case;
use super::check::Stats;
use super::judge;
use super::*;

/// The first ten change one line on both sides, the others are of several
/// files.
fn cases() -> Vec<Case> {
    vec![
        Case {
            org: true,
            merges: true,
            orders: vec![vec![7, 99, 3, 4, 4], vec![5, 5, 99, 0]],
            steps: vec![
                Edit("a.outline", Replace, 2),
                Go(0),
                Holon("p1", Replace, 0),
                Go(0),
                Holon("p1", Replace, 2),
                Go(0),
                Edit("a.outline", Replace, 1),
                Go(8),
                Edit("a.outline", CutWords, 0),
                Edit("b.outline", Replace, 1),
                Go(3),
                Holon("p2", Append, 1),
                Go(0),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![4, 99, 99, 5], vec![7, 6, 4]],
            steps: vec![
                Edit("b.outline", Append, 1),
                Go(7),
                Holon("p1", Replace, 0),
                Go(10),
                Holon("p2", Replace, 2),
                Go(2),
                Edit("a.outline", CutWords, 0),
                Edit("a.outline", Replace, 2),
                Go(0),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![5, 0, 5, 4, 4, 0], vec![4, 5, 6, 99, 3]],
            steps: vec![
                Edit("b.outline", Replace, 1),
                Go(11),
                Edit("a.outline", Append, 1),
                Go(8),
                Holon("p1", Append, 0),
                Go(12),
                Edit("a.outline", Replace, 1),
                Go(2),
                Holon("p1", Replace, 1),
                Go(8),
                Edit("a.outline", CutWords, 0),
                Edit("a.outline", Replace, 2),
                Go(3),
                Edit("b.outline", Append, 1),
                Go(11),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![7], vec![0, 7]],
            steps: vec![
                Holon("p2", Replace, 2),
                Go(2),
                Holon("p1", Append, 0),
                Go(10),
                Edit("a.outline", Append, 2),
                Go(10),
                Edit("a.outline", CutWords, 0),
                Holon("p2", Append, 1),
                Go(5),
                Edit("b.outline", Append, 1),
                Go(2),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![7, 6, 0, 3, 99, 7, 7], vec![2]],
            steps: vec![
                Holon("p1", Append, 0),
                Rest,
                Edit("b.outline", Replace, 2),
                Go(0),
                Holon("p1", CutWords, 0),
                Go(0),
                Holon("p1", Replace, 2),
                Go(13),
                Edit("a.outline", Append, 1),
                Go(9),
                Edit("a.outline", Append, 0),
                Holon("p1", Replace, 1),
                Go(0),
                Holon("p2", Append, 1),
                Go(0),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![7, 99, 99, 99, 99, 6], vec![7, 99, 4, 99, 99, 7, 6]],
            steps: vec![
                Holon("p1", Append, 0),
                Rest,
                Edit("b.outline", Append, 1),
                Go(0),
                Edit("a.outline", CutWords, 0),
                Go(8),
                Edit("b.outline", Append, 1),
                Go(3),
                Holon("p1", Replace, 0),
                Holon("p1", Replace, 1),
                Go(4),
                Holon("p2", Append, 1),
                Go(4),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![4, 1, 3], vec![5, 2]],
            steps: vec![
                Holon("p1", Append, 1),
                Go(0),
                Edit("a.outline", CutWords, 0),
                Go(9),
                Holon("p1", Append, 0),
                Edit("b.outline", Replace, 2),
                Go(13),
                Edit("b.outline", Append, 1),
                Go(0),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![99, 0, 99, 99, 2, 3], vec![5]],
            steps: vec![
                Edit("b.outline", Append, 2),
                Go(0),
                Edit("a.outline", CutWords, 0),
                Go(6),
                Holon("p1", Append, 1),
                Go(11),
                Holon("p2", Replace, 2),
                Go(0),
                Holon("p1", Append, 0),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![2, 3, 5, 7, 5, 7, 6], vec![4]],
            steps: vec![
                Holon("p1", Append, 0),
                Rest,
                Holon("p1", Append, 1),
                Go(5),
                Holon("p1", Replace, 0),
                Go(13),
                Edit("a.outline", Append, 1),
                Go(3),
                Edit("a.outline", CutWords, 0),
                Holon("p1", Replace, 2),
                Go(5),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![7, 1, 99, 2, 4, 99, 3], vec![0, 3, 1]],
            steps: vec![
                Edit("a.outline", Append, 0),
                Go(0),
                Edit("b.outline", Replace, 2),
                Go(6),
                Edit("a.outline", Append, 2),
                Go(10),
                Holon("p1", CutWords, 0),
                Edit("b.outline", Replace, 1),
                Go(13),
                Holon("p2", Replace, 1),
                Go(0),
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![4], vec![2]],
            steps: vec![
                NoSwap,
                Edit("#1", Replace, 7),
                Edit("#0", Add, 2),
                Exchange("#2", "*0"),
                NewPageBelow("@0", "d", 6),
                Edit("#0", Delete, 6),
                Under("@2", "@1"),
                Rename("#0", "f/d.outline"),
                Rest,
                Closed("f", true),
                Holon("@2", Add, 0),
                Readable("#0", false),
                Closed("f", false),
                Move {
                    page: "@0",
                    at: 6,
                    to: "@1",
                    to_at: 6,
                },
                Holon("@1", Delete, 1),
                Readable("!0", true),
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![1], vec![4, 99, 5, 99, 1]],
            steps: vec![
                Holon("@0", Append, 6),
                Holon("@1", Add, 0),
                Rest,
                Edit("#0", Append, 5),
                Name("@0", "b"),
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*0",
                    to_at: 5,
                    what: CutWithAllBelow,
                    paste_first: true,
                    between: 1,
                    typed: Some(AfterTheSaves(12)),
                }),
                NewPageBelow("@0", "a", 2),
                Carry(Carried {
                    from: "#0",
                    at: 2,
                    to: "*0",
                    to_at: 1,
                    what: CutWithAllBelow,
                    paste_first: true,
                    between: 1,
                    typed: None,
                }),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![1], vec![99, 4, 0]],
            steps: vec![
                Conflict("#2", true),
                Carry(Carried {
                    from: "#0",
                    at: 7,
                    to: "*1",
                    to_at: 0,
                    what: CutAlone,
                    paste_first: true,
                    between: 0,
                    typed: Some(BetweenTheSaves(3)),
                }),
                Go(6),
                Rest,
                CopyFile("#1", "+2"),
                Go(4),
                Name("@2", "c more"),
                Rest,
                DeleteFile("#0"),
                Go(0),
                BringBack,
                Go(10),
                Name("@1", "a"),
                Rest,
                Conflict("", false),
                NewPageBelow("@0", "n", 6),
                Edit("#0", Delete, 6),
                Go(11),
                Carry(Carried {
                    from: "#1",
                    at: 5,
                    to: "*1",
                    to_at: 5,
                    what: CutAlone,
                    paste_first: true,
                    between: 6,
                    typed: None,
                }),
                Wait(1),
                Carry(Carried {
                    from: "#1",
                    at: 4,
                    to: "*1",
                    to_at: 4,
                    what: CutWithAllBelow,
                    paste_first: false,
                    between: 0,
                    typed: None,
                }),
                Go(10),
                Name("@0", "c more"),
            ],
        },
        Case {
            org: true,
            merges: true,
            orders: vec![vec![1, 0, 99, 99, 6, 4, 99], vec![1]],
            steps: vec![
                Edit("#1", Replace, 7),
                Carry(Carried {
                    from: "#0",
                    at: 7,
                    to: "*1",
                    to_at: 1,
                    what: CutWithAllBelow,
                    paste_first: true,
                    between: 0,
                    typed: None,
                }),
                Go(6),
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*1",
                    to_at: 6,
                    what: CutAlone,
                    paste_first: false,
                    between: 0,
                    typed: Some(BetweenTheSaves(11)),
                }),
                Go(2),
                ShiftHolon(
                    "@2",
                    Shift {
                        at: 5,
                        count: 3,
                        to: 2,
                    },
                ),
                Go(1),
                NewPageBelow("@0", "a", 3),
                Carry(Carried {
                    from: "#0",
                    at: 3,
                    to: "*0",
                    to_at: 7,
                    what: CutWithAllBelow,
                    paste_first: false,
                    between: 7,
                    typed: None,
                }),
                DeleteFile("#0"),
                Go(7),
                BringBack,
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*0",
                    to_at: 5,
                    what: CutAlone,
                    paste_first: true,
                    between: 1,
                    typed: Some(BetweenTheSaves(9)),
                }),
                Wait(17),
            ],
        },
        Case {
            org: true,
            merges: false,
            orders: vec![vec![2, 3, 4, 99, 2], vec![3, 7, 2, 99, 99]],
            steps: vec![
                NewPageBelow("@0", "d", 1),
                Carry(Carried {
                    from: "#0",
                    at: 1,
                    to: "*0",
                    to_at: 1,
                    what: CutWithAllBelow,
                    paste_first: false,
                    between: 1,
                    typed: None,
                }),
                Holon("@2", Delete, 2),
                Rest,
                Rename("#0", "f/d.outline"),
                Rest,
                Closed("f", true),
                Rename("#1", "+0"),
                Edit("#2", Replace, 6),
                NewFile("+1", Some("n1")),
                Rest,
                Carry(Carried {
                    from: "#1",
                    at: 4,
                    to: "*0",
                    to_at: 3,
                    what: CutWithAllBelow,
                    paste_first: true,
                    between: 0,
                    typed: None,
                }),
                Holon("@0", Replace, 2),
                Rest,
                SaveLate(2),
                Closed("f", false),
                Readable("#1", false),
                Rest,
            ],
        },
        Case {
            org: false,
            merges: true,
            orders: vec![vec![0, 3], vec![99]],
            steps: vec![
                Move {
                    page: "@1",
                    at: 4,
                    to: "@0",
                    to_at: 5,
                },
                Go(10),
                NewPageBelow("@0", "c more", 5),
                Carry(Carried {
                    from: "#0",
                    at: 5,
                    to: "*0",
                    to_at: 13,
                    what: CutWithAllBelow,
                    paste_first: false,
                    between: 13,
                    typed: None,
                }),
                Wait(7),
                NewPage("x/n"),
                Go(2),
                Rest,
                ShiftHolon(
                    "@0",
                    Shift {
                        at: 3,
                        count: 2,
                        to: 2,
                    },
                ),
                Go(6),
                Rest,
                Name("@0", "c"),
                Go(10),
                ShiftIn(
                    "#0",
                    Shift {
                        at: 4,
                        count: 1,
                        to: 2,
                    },
                ),
                Go(9),
                Rest,
                Move {
                    page: "@1",
                    at: 5,
                    to: "@0",
                    to_at: 6,
                },
                Wait(11),
            ],
        },
        Case {
            org: false,
            merges: false,
            orders: vec![vec![4, 0], vec![99]],
            steps: vec![
                Edit("#1", Add, 2),
                Rename("#0", "f/d.outline"),
                Rest,
                RenameFolder("f", "g"),
                Carry(Carried {
                    from: "#0",
                    at: 2,
                    to: "*0",
                    to_at: 5,
                    what: CutAlone,
                    paste_first: false,
                    between: 0,
                    typed: Some(AfterTheSaves(13)),
                }),
                Checkout(true),
                Carry(Carried {
                    from: "#0",
                    at: 3,
                    to: "*1",
                    to_at: 3,
                    what: CutAlone,
                    paste_first: true,
                    between: 8,
                    typed: None,
                }),
                Conflict("#2", true),
                Holon("@2", Append, 7),
                Rest,
            ],
        },
        // Each order keeps another copy of the text at the switch.
        Case {
            org: true,
            merges: false,
            orders: vec![vec![3, 6, 99, 3, 5], vec![99, 5, 99, 7, 99, 7, 5]],
            steps: vec![
                NoSwap,
                Carry(Carried {
                    from: "#1",
                    at: 3,
                    to: "*0",
                    to_at: 5,
                    what: CutAlone,
                    paste_first: true,
                    between: 3,
                    typed: Some(AfterTheSaves(1)),
                }),
                Edit("#0", Append, 7),
                Rest,
                Switch,
                Go(7),
                Switch,
                Holon("@1", Replace, 3),
                NewPageBelow("@0", "n", 4),
                Carry(Carried {
                    from: "#0",
                    at: 4,
                    to: "*0",
                    to_at: 7,
                    what: CutWithAllBelow,
                    paste_first: true,
                    between: 7,
                    typed: None,
                }),
                Carry(Carried {
                    from: "#1",
                    at: 4,
                    to: "*1",
                    to_at: 3,
                    what: CutWithAllBelow,
                    paste_first: false,
                    between: 8,
                    typed: Some(AfterTheSaves(2)),
                }),
                Move {
                    page: "@0",
                    at: 3,
                    to: "@0",
                    to_at: 5,
                },
            ],
        },
    ]
}

/// Assures that two orders with other ends have a counted reason, on states
/// that the draws reach seldom.
#[test]
fn files_two_orders_that_had_other_ends() {
    let mut stats = Stats::default();
    for case in cases() {
        stats.case(&case);
    }
    stats.report();
    for what in [judge::OTHER_ACTS, judge::OTHER_MOMENT] {
        assert!(stats.compared.times(what) > 0, "never came: {what}");
    }
    assert_eq!(stats.compared.times(judge::OTHER_FOLDER), 0);
}

/// The third line of the file is another one before and after Holon deletes it
/// there.
#[test]
fn files_an_edit_meets_another_line_in_each_order() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in 0..12 {
            stats.case(&Case {
                org,
                merges: false,
                orders: vec![vec![0], vec![99], vec![1, 0, 2], vec![99, 1, 1, 0]],
                steps: vec![
                    Holon("p1", Delete, 2),
                    Go(go),
                    Edit("a.outline", Replace, 2),
                ],
            });
        }
    }
    stats.report();
    assert!(stats.compared.full > 0);
}

/// Assures that the words of both sides stand in one sequence, no matter how
/// far a write was when the person saved. All words stand in each order, so
/// only rule 8 sees another sequence.
#[test]
fn files_two_words_for_one_line_stand_alike_in_each_order() {
    let mut stats = Stats::default();
    for org in [false, true] {
        for go in 0..16 {
            stats.case(&Case {
                org,
                merges: true,
                orders: vec![vec![0], vec![99], vec![1, 0, 2], vec![99, 1, 1, 0]],
                steps: vec![
                    Rest,
                    Holon("p1", Append, 1),
                    Go(go),
                    Edit("a.outline", Append, 1),
                ],
            });
        }
    }
    stats.report();
    assert!(stats.compared.full > 0);
}

/// Assures that a word that Holon types after both saves of a carried line
/// stands at the end of each single order. Rule 8 does not say so: it takes an
/// order in which the line was away as another act.
#[test]
fn files_a_word_typed_after_the_saves_of_a_carried_line_stands_in_each_order() {
    let mut stats = Stats::default();
    let (mut stands, mut never_typed, mut lost) = (0, 0, vec![]);
    for merges in [false, true] {
        for paste_first in [false, true] {
            for go in 0..14 {
                let carry = Carry(Carried {
                    from: "a.outline",
                    at: 0,
                    to: "b.outline",
                    to_at: 1,
                    what: CutAlone,
                    paste_first,
                    between: 0,
                    typed: Some(AfterTheSaves(go)),
                });
                let case = Case {
                    org: false,
                    merges,
                    orders: vec![vec![0], vec![1], vec![99], vec![99, 4, 0]],
                    steps: vec![carry],
                };
                for order in &case.orders {
                    let seen = stats.run(&case, order).unwrap_or_else(|red| {
                        panic!("{case:?} {order:?}: {} {}", red.class, red.why)
                    });
                    let typed = seen.acts.iter().any(|act| act.contains("w7"));
                    match (typed, judge::end_of(&seen).words.contains("w7")) {
                        (false, _) => never_typed += 1,
                        (true, true) => stands += 1,
                        (true, false) => lost.push(format!(
                            "{order:?} {case:?} {:?} {:?}",
                            seen.acts, seen.notices
                        )),
                    }
                }
            }
        }
    }
    println!(
        "typed and stands {stands}, never typed {never_typed}, lost {}",
        lost.len()
    );
    assert!(lost.is_empty(), "{}", lost.join("\n"));
    assert!(stands > 0 && never_typed > 0);
}

/// The user types into a line in Holon when a person has carried it and both
/// files are saved. The line can stand on both pages then, and a notice names
/// it.
// Example, not a PBT: one case of the test above, with the check of the notice.
#[test]
fn files_a_carried_line_typed_into_after_the_saves_stands_two_times_only_with_a_notice() {
    let case = Case {
        org: false,
        merges: false,
        orders: vec![vec![0], vec![99]],
        steps: vec![Carry(Carried {
            from: "a.outline",
            at: 0,
            to: "b.outline",
            to_at: 1,
            what: CutAlone,
            paste_first: true,
            between: 0,
            typed: Some(AfterTheSaves(2)),
        })],
    };
    let mut stats = Stats::default();
    for order in &case.orders {
        let seen = stats.run(&case, order).unwrap_or_else(|red| {
            panic!(
                "{order:?}: {} {}\n{}",
                red.class,
                red.why,
                red.trace.join("\n")
            )
        });
        let has_word = |l: &&Line| l.text.split_whitespace().any(|word| word == "w1");
        let lines = seen.store.values().flatten().filter(has_word);
        let ids: BTreeSet<&str> = lines.filter_map(|l| l.id.as_deref()).collect();
        let is_told = seen.notices.iter().any(|n| {
            matches!(&n.about, About::Line(l) if ids.contains(l.id()))
                || matches!(&n.what, What::LinesStay(stay) if stay.iter().any(|l| ids.contains(l.id())))
        });
        assert!(
            !ids.is_empty() && (ids.len() == 1 || is_told),
            "{order:?}: w1 stands in {ids:?}, told {:?}\n{}",
            seen.notices,
            stats.last_trace.join("\n")
        );
    }
}
