//! Fixed cases of typed words that went without a notice.

use super::case::Action;
use super::case::SaveHow;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra;
use super::fault_cases::open;
use super::fault_cases::save;
use super::property::Start;
use super::property::Want;

fn text(buffer: usize, op: TextOp) -> Action {
    Action::Type {
        buffer,
        op,
        at: 1,
        other: 0,
    }
}

/// Program 0 deletes the file and makes it again, program 1 saves its new word
/// in between, and program 2 empties that file. Program 2 read the new word
/// before, or not.
fn emptied(read: bool) -> Vec<Action> {
    let mut steps = vec![open(0), open(1)];
    let word = [text(1, TextOp::AddBlock(1)), save(1)];
    let half = |buffer, how| Action::Save { buffer, how };
    if read {
        steps.extend(word);
        steps.push(open(2));
    } else {
        steps.push(open(2));
        steps.push(text(1, TextOp::AddBlock(1)));
    }
    steps.extend([
        half(0, SaveHow::DeleteCreate),
        half(1, SaveHow::Rename),
        half(2, SaveHow::EmptyThenWrite),
        Action::Rest,
    ]);
    steps
}

/// A program takes a line out, or not, and Holon brings it back.
fn taken_out_and_back() -> Vec<(String, Start, Vec<Action>, Want)> {
    let mut cases = Vec::new();
    use super::case::Action::*;
    let holon = |op: HolonOp, at: usize| Holon { op, at, other: 0 };
    let cut = |at: usize| {
        vec![
            open(0),
            Type {
                buffer: 0,
                op: TextOp::DeleteBlock(1),
                at,
                other: 0,
            },
            save(0),
        ]
    };
    for (name, steps) in [
        (
            "a program deletes a line, then Holon deletes the page and brings it back",
            [cut(1), vec![DeletePage, PageBack, Rest]].concat(),
        ),
        (
            "a program deletes a line, then Holon deletes the line and brings it back",
            [
                cut(1),
                vec![
                    holon(HolonOp::Delete, 1),
                    holon(HolonOp::BringBack, 0),
                    Rest,
                ],
            ]
            .concat(),
        ),
        (
            "a program deletes a line, and Holon deletes the page and brings it back two times",
            [
                cut(1),
                vec![DeletePage, PageBack, DeletePage, PageBack, Rest],
            ]
            .concat(),
        ),
        (
            "Holon deletes the page, a program deletes a line, and the page comes back",
            [vec![DeletePage], cut(1), vec![PageBack, Rest]].concat(),
        ),
        (
            "a program deletes a line and puts it back, then Holon deletes the page and brings it back",
            [
                cut(1),
                vec![Undo { buffer: 0 }, save(0), DeletePage, PageBack, Rest],
            ]
            .concat(),
        ),
        (
            "a program deletes a line, Holon edits it, deletes the page and brings it back",
            [
                cut(1),
                vec![holon(HolonOp::Edit, 1), DeletePage, PageBack, Rest],
            ]
            .concat(),
        ),
        (
            "an old window saves the page without a new line, then Holon deletes the page and brings it back",
            vec![
                open(0),
                open(1),
                text(1, TextOp::AddBlock(3)),
                save(1),
                Settle,
                save(0),
                DeletePage,
                PageBack,
                Rest,
            ],
        ),
        (
            "a window opens the empty file between two halves of a save, saves its lines over the page, then Holon deletes the page and brings it back",
            vec![
                open(2),
                Action::Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                open(1),
                text(1, TextOp::AddBlock(3)),
                Settle,
                save(1),
                DeletePage,
                PageBack,
                Rest,
            ],
        ),
        (
            "an old window saves the page without a new line while the page is deleted, and the page comes back",
            vec![
                open(0),
                open(1),
                text(1, TextOp::AddBlock(3)),
                save(1),
                Settle,
                DeletePage,
                save(0),
                PageBack,
                Rest,
            ],
        ),
        (
            "an old window saves the page without a new line, another program saves the line again, then Holon deletes the page and brings it back",
            vec![
                open(0),
                open(1),
                text(1, TextOp::AddBlock(3)),
                save(1),
                Settle,
                open(2),
                save(0),
                save(2),
                DeletePage,
                PageBack,
                Rest,
            ],
        ),
        (
            "an old window saves the page without a new line, Holon edits the line, deletes the page and brings it back",
            vec![
                open(0),
                open(1),
                text(1, TextOp::AddBlock(1)),
                save(1),
                Settle,
                save(0),
                holon(HolonOp::Edit, 1),
                holon(HolonOp::Edit, 2),
                DeletePage,
                PageBack,
                Rest,
            ],
        ),
        (
            "an old window saves the page without a new line, Holon reads it, and the page is deleted and comes back",
            vec![
                open(0),
                open(1),
                text(1, TextOp::AddBlock(3)),
                save(1),
                Settle,
                save(0),
                Rest,
                DeletePage,
                PageBack,
                Rest,
            ],
        ),
    ] {
        cases.push((name.into(), Start::Both, steps, Want::Nothing));
    }
    cases
}

/// Holon sets a value on a line, and an old window saves the page without the
/// new line. A window that read the new line, or not, garbled the text before,
/// or none did. Both read no id of the new line.
fn hidden_over_garbled() -> Vec<(String, Start, Vec<Action>, Want)> {
    let mut cases = Vec::new();
    for (op, garbled) in [
        (HolonOp::SetHidden, Some(1)),
        (HolonOp::SetHidden, Some(2)),
        (HolonOp::SetHidden, None),
        (HolonOp::Edit, Some(1)),
    ] {
        for at in 0..3 {
            let mut steps = vec![
                open(0),
                open(1),
                open(2),
                text(1, TextOp::AddBlock(1)),
                save(1),
                Action::Settle,
            ];
            if let Some(by) = garbled {
                steps.extend([text(by, TextOp::Garble), save(by), Action::Settle]);
            }
            steps.extend([Action::Holon { op, at, other: 0 }, save(0), Action::Rest]);
            cases.push((
                format!("Holon does {op:?} at line {at}, and an old window saves the page without a new line, garbled before by {garbled:?}"),
                Start::Both,
                steps,
                Want::Nothing,
            ));
        }
    }
    cases.push((
        "Holon sets a value on a new line, and over a garbled text the program that typed the line saves the page without it".into(),
        Start::Both,
        vec![
            open(1),
            text(1, TextOp::AddBlock(1)),
            save(1),
            open(2),
            Action::Settle,
            text(2, TextOp::Garble),
            save(2),
            Action::Settle,
            Action::Holon {
                op: HolonOp::SetHidden,
                at: 1,
                other: 0,
            },
            text(1, TextOp::DeleteBlock(1)),
            save(1),
            Action::Rest,
        ],
        Want::Nothing,
    ));
    cases.push((
        "a program saves a garbled text over a line with a hidden value, and the line stands"
            .into(),
        Start::Both,
        vec![
            Action::Holon {
                op: HolonOp::SetHidden,
                at: 1,
                other: 0,
            },
            Action::Rest,
            open(1),
            text(1, TextOp::Garble),
            save(1),
            Action::Rest,
        ],
        Want::Nothing,
    ));
    cases.push((
        "a window opens the page while a save has emptied it, and saves the blank text over a line with a hidden value"
            .into(),
        Start::Both,
        vec![
            Action::Holon {
                op: HolonOp::SetHidden,
                at: 1,
                other: 0,
            },
            Action::Rest,
            open(2),
            Action::Save {
                buffer: 2,
                how: SaveHow::EmptyThenWrite,
            },
            open(1),
            open(2),
            Action::Settle,
            save(1),
            Action::Rest,
        ],
        Want::Nothing,
    ));
    cases
}

/// Two programs type over one line in two slots, and Holon deletes the page and
/// brings it back: the newer typing has the line, a kept copy the other one.
fn typed_in_two_slots() -> (String, Start, Vec<Action>, Want) {
    let late = |buffer| Action::Late { buffer };
    let edit_first = || Action::Holon {
        op: HolonOp::Edit,
        at: 0,
        other: 0,
    };
    let edit = |buffer| text(buffer, TextOp::Edit);
    let extra = |extra| Action::Extra(extra);
    let steps = vec![
        open(0),
        edit_first(),
        Action::Settle,
        open(1),
        edit_first(),
        Action::Settle,
        Action::Rest,
        Action::DamagePage {
            at: 1,
            lines_gone: false,
        },
        edit(0),
        late(0),
        extra(Extra::Pass { ms: 2000 }),
        edit(1),
        late(1),
        extra(Extra::Pass { ms: 0 }),
        edit(0),
        late(0),
        extra(Extra::SlotsWait { older: 0, newer: 1 }),
        Action::DamagePage {
            at: 1,
            lines_gone: false,
        },
        Action::DeletePage,
        Action::Settle,
        Action::PageBack,
        Action::Rest,
        extra(Extra::WordKept("w7")),
        extra(Extra::OneCopy("w8")),
    ];
    let name = "two programs type over one line in two slots, and Holon deletes the page and brings it back";
    (name.into(), Start::Both, steps, Want::Nothing)
}

pub fn cases() -> Vec<(String, Start, Vec<Action>, Want)> {
    let emptied = [false, true].map(|read| {
        (
            format!("a word goes with a file that another program emptied, read before: {read}"),
            Start::Both,
            emptied(read),
            Want::Nothing,
        )
    });
    emptied
        .into_iter()
        .chain(taken_out_and_back())
        .chain(hidden_over_garbled())
        .chain([typed_in_two_slots()])
        .collect()
}
