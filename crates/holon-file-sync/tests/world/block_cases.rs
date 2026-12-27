//! Fixed cases of lines that go to another place, alone and with their
//! neighbours.

use holon_file_sync::notice::What;

use super::calls::Kind;
use super::case::Action;
use super::case::SaveHow;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::open;
use super::fault_cases::save;
use super::places::TOS;
use super::places::To;
use super::property::Start;
use super::property::Want;
use super::property::run_checked;

/// Two lines `a` and `c` at the top level, four below `a`, three behind `c`.
fn grown() -> Vec<Action> {
    vec![
        open(0),
        text(TextOp::AddBlock(3), 2, 0),
        text(TextOp::AddBlock(3), 6, 0),
        save(0),
        Action::Rest,
    ]
}

fn text(op: TextOp, at: usize, other: usize) -> Action {
    Action::Type {
        buffer: 0,
        op,
        at,
        other,
    }
}

fn by_file(steps: Vec<Action>) -> Vec<Action> {
    let mut all = vec![open(0)];
    all.extend(steps);
    all.push(save(0));
    all
}

pub fn block_cases() -> Vec<(String, Start, Vec<Action>, Want)> {
    let mut cases = Vec::new();
    let mut case = |name: String, steps: Vec<Action>| {
        let steps = [grown(), steps, vec![Action::Rest]].concat();
        cases.push((name, Start::Both, steps, Want::Nothing));
    };
    for n in 1..=3 {
        for to in TOS {
            // The first two lines below `a` go behind the last two.
            let (at, other) = if to == To::Behind { (1, 2) } else { (1, 1) };
            case(
                format!("a program moves {n} neighbours: {to:?}"),
                by_file(vec![text(TextOp::MoveBlock { n, to }, at, other)]),
            );
            let op = HolonOp::MoveBlock { n, to };
            case(
                format!("Holon moves {n} neighbours: {to:?}"),
                vec![Action::Holon { op, at, other }],
            );
        }
    }
    for n in [2, 3] {
        case(
            format!("a program deletes {n} neighbours"),
            by_file(vec![text(TextOp::DeleteBlock(n), 1, 0)]),
        );
        case(
            format!("Holon deletes {n} neighbours"),
            vec![Action::Holon {
                op: HolonOp::DeleteBlock(n),
                at: 1,
                other: 0,
            }],
        );
        case(
            format!("a program pastes a list of {n} new lines"),
            by_file(vec![text(TextOp::AddBlock(n), 1, 0)]),
        );
        case(
            format!("Holon pastes a list of {n} new lines"),
            vec![Action::Holon {
                op: HolonOp::AddBlock(n),
                at: 1,
                other: 0,
            }],
        );
    }
    case(
        "Holon and a program each move two other neighbours".into(),
        vec![
            open(0),
            text(
                TextOp::MoveBlock {
                    n: 2,
                    to: To::Behind,
                },
                1,
                2,
            ),
            Action::Holon {
                op: HolonOp::MoveBlock {
                    n: 2,
                    to: To::First,
                },
                at: 5,
                other: 0,
            },
            save(0),
        ],
    );
    let mut quiet = Vec::new();
    // The first line at the top with all below it, one line, two neighbours.
    for (n, at) in [(1, 0), (1, 1), (2, 1)] {
        for (when, between) in [
            ("at once", None),
            ("after Holon read the file", Some(Action::Settle)),
            ("after a rest", Some(Action::Rest)),
        ] {
            let mut steps = vec![
                Action::Holon {
                    op: HolonOp::SetHidden,
                    at: 1,
                    other: 0,
                },
                Action::Rest,
                open(0),
                text(TextOp::CutBlock(n), at, 0),
                save(0),
            ];
            steps.extend(between);
            steps.extend([text(TextOp::InsertCut, 7, 0), save(0)]);
            quiet.push((
                format!("a program cuts {n} from {at} and inserts them {when}, in two saves"),
                steps,
            ));
        }
        quiet.push((
            format!("a program copies {n} from {at}, inserts them, and then deletes the first"),
            vec![
                open(0),
                text(TextOp::CopyBlock(n), at, 0),
                text(TextOp::InsertCut, 7, 0),
                save(0),
                text(TextOp::DeleteBlock(n), at, 0),
                save(0),
            ],
        ));
    }
    let swap = TextOp::MoveBlock {
        n: 1,
        to: To::Behind,
    };
    // Below `a` the file swaps the first two lines and Holon the second and
    // the third one: a ring. The last two lines of the page are beside it.
    case(
        "a ring of wishes, and the file swaps two other lines".into(),
        vec![
            open(0),
            text(swap, 1, 1),
            text(swap, 7, 6),
            Action::Holon {
                op: HolonOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                at: 2,
                other: 1,
            },
            save(0),
        ],
    );
    let swapped = |buffer: usize| Action::Type {
        buffer,
        op: swap,
        at: 0,
        other: 0,
    };
    let release = |kind: Kind| Action::ReleaseKind {
        kind,
        fault: Fault::Before,
    };
    for (name, steps) in quiet {
        let steps = [grown(), steps, vec![Action::Rest]].concat();
        let none = Want::Lacks("of any kind", |_| true);
        cases.push((name, Start::Both, steps, none));
    }
    for (name, last) in [
        (
            "a page that Holon deleted, two programs save its file again, and one deletes and makes it",
            vec![Action::Save {
                buffer: 0,
                how: SaveHow::DeleteCreate,
            }],
        ),
        (
            "a page that Holon deleted, two programs save its file again, and the user deletes it",
            vec![Action::DeleteFile],
        ),
    ] {
        let steps = vec![
            open(0),
            text(TextOp::AddBlock(3), 0, 0),
            save(0),
            Action::Rest,
            Action::DeletePage,
            release(Kind::List),
            swapped(0),
            save(0),
            Action::CutSlots,
            open(0),
            swapped(0),
            save(0),
            Action::Settle,
            open(1),
            swapped(1),
            save(1),
        ];
        let steps = [steps, last, vec![Action::Rest]].concat();
        cases.push((name.into(), Start::Both, steps, Want::Nothing));
    }
    cases.extend(refused_text_goes());
    cases
}

/// Holon deleted the page and no listing proved it yet. A program saves a text
/// that is no page, and the user deletes the file.
fn refused_text_goes() -> Vec<(String, Start, Vec<Action>, Want)> {
    let copy = Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. }));
    let swap = TextOp::MoveBlock {
        n: 1,
        to: To::Behind,
    };
    [
        (
            "cut in a letter",
            vec![Action::CutSlots],
            swap,
            Want::Nothing,
        ),
        ("without a page", vec![], TextOp::Garble, copy),
    ]
    .map(|(how, cut, op, want)| {
        let steps = vec![
            open(0),
            text(TextOp::AddBlock(3), 0, 0),
            save(0),
            Action::Rest,
            Action::DeletePage,
            Action::ReleaseKind {
                kind: Kind::List,
                fault: Fault::Before,
            },
            text(swap, 0, 0),
            save(0),
        ];
        let again = vec![
            open(0),
            text(op, 0, 0),
            save(0),
            Action::Settle,
            Action::DeleteFile,
            Action::Rest,
        ];
        let name =
            format!("a page that Holon deleted, its file comes {how} and the user deletes it");
        (name, Start::Both, [steps, cut, again].concat(), want)
    })
    .into()
}

/// The same cases as in the property, where one red example hides the others.
// Example, not a PBT: the property draws these steps; this names the cause.
#[test]
fn a_refused_text_of_a_deleted_page_goes_with_its_file_and_holon_rests() {
    let old = (block_cases().into_iter())
        .filter(|(name, ..)| name.ends_with("save its file again, and the user deletes it"));
    let cases: Vec<_> = old.chain(refused_text_goes()).collect();
    assert_eq!(cases.len(), 3);
    for (name, start, steps, want) in cases {
        for (org, no_swap) in [(false, false), (false, true), (true, false), (true, true)] {
            run_checked(org, start, no_swap, &steps, want, true)
                .unwrap_or_else(|red| panic!("{name}, org {org}, no_swap {no_swap}: {red}"));
        }
    }
}
