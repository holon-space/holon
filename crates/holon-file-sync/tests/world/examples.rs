//! The fixed cases of the property: each is an explicit list of steps that
//! the property runs before the random cases.

use holon_file_sync::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Overruled;

use super::calls::Kind;
use super::case::Action;
use super::case::SaveHow;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra as E;
use super::notices::gone_with_news;
use super::places::To;
use super::property::Start;
use super::property::Want;
use super::records::MOST_LOST;

fn holon(op: HolonOp, at: usize) -> Action {
    Action::Holon { op, at, other: 0 }
}

fn typed(op: TextOp, at: usize) -> Action {
    Action::Type {
        buffer: 0,
        op,
        at,
        other: 0,
    }
}

const OPEN: Action = Action::Open { buffer: 0 };
const SAVE: Action = Action::Save {
    buffer: 0,
    how: SaveHow::InPlace,
};

/// Three times in a row Holon edits a line while the take-in applies.
fn three_stale() -> Vec<Action> {
    use Action::*;
    let mut steps = vec![
        holon(HolonOp::AddAfter, 1),
        holon(HolonOp::AddAfter, 2),
        Rest,
        OPEN,
    ];
    steps.extend((0..4).map(|line| typed(TextOp::Edit, line)));
    steps.push(SAVE);
    for line in 0..3 {
        steps.extend([
            RunUntil(Kind::Apply),
            holon(HolonOp::Edit, line),
            ReleaseKind {
                kind: Kind::Apply,
                fault: Fault::None,
            },
        ]);
    }
    steps
}

/// Steps on [`Start::Both`] after which the core makes a call of this kind,
/// and the end of that call.
pub fn fault_of(kind: Kind, fault: Fault) -> Vec<Action> {
    use Kind::*;
    let edit = holon(HolonOp::Edit, 0);
    let mut steps = match kind {
        List => vec![Action::WatchLost],
        Read | Apply => vec![OPEN, typed(TextOp::Edit, 0), SAVE],
        View | Save | SaveRecords | Change | FreeSlot | LookAtSlot => vec![edit],
        ApplyDecided => three_stale(),
        ReadSlot => vec![
            OPEN,
            edit,
            Action::Rest,
            typed(TextOp::Edit, 1),
            Action::Late { buffer: 0 },
            Action::Advance { ms: 600_100 },
        ],
        Keep => vec![
            OPEN,
            edit,
            Action::Rest,
            typed(TextOp::Garble, 0),
            Action::Late { buffer: 0 },
            Action::Advance { ms: 600_100 },
        ],
        RemoveSlot => vec![edit, Action::Rest, Action::Advance { ms: 600_100 }],
        Follow => vec![
            holon(HolonOp::SetShown, 0),
            Action::Rest,
            OPEN,
            typed(TextOp::Edit, 1),
            SAVE,
        ],
    };
    steps.push(Action::ReleaseKind { kind, fault });
    steps
}

/// The fixed cases, each run through the same property before the random
/// ones: (name, start, steps, notice wanted).
pub fn static_examples() -> Vec<(&'static str, Start, Vec<Action>, Want)> {
    use Action::*;
    let typed_in_1 = |op, at| Type {
        buffer: 1,
        op,
        at,
        other: 0,
    };
    let take_in_then = |op| {
        vec![
            OPEN,
            typed(TextOp::Edit, 0),
            SAVE,
            RunUntil(Kind::Apply),
            holon(op, 1),
            Rest,
        ]
    };
    // The user empties the file, Holon edits a line, and the answer comes on
    // the versions from before that edit; then the question that stands now.
    let late_answer = |pick| {
        let answer = |old| Answer {
            at: 0,
            pick,
            agent: false,
            old,
        };
        vec![
            OPEN,
            typed(TextOp::Delete, 0),
            typed(TextOp::Delete, 0),
            SAVE,
            Settle,
            holon(HolonOp::Edit, 0),
            Settle,
            answer(true),
            Settle,
            answer(false),
            Rest,
        ]
    };
    // A line that is no outline, and the answer RewriteFromStore to it.
    let answered_garble = || {
        vec![
            OPEN,
            typed(TextOp::Garble, 0),
            SAVE,
            Settle,
            Answer {
                at: 0,
                pick: 0,
                agent: false,
                old: false,
            },
        ]
    };
    let mut slot_read_late = fault_of(Kind::ReadSlot, Fault::Late);
    slot_read_late.extend([Late { buffer: 0 }, EndLate { at: 0 }, Rest]);
    let ends = |at| Release {
        at,
        fault: Fault::None,
    };
    let mut deleted_then_edited = vec![
        holon(HolonOp::AddAfter, 1),
        holon(HolonOp::AddAfter, 2),
        Rest,
        OPEN,
    ];
    deleted_then_edited.extend((0..3).map(|_| typed(TextOp::Delete, 1)));
    deleted_then_edited.extend([typed(TextOp::Edit, 1), SAVE]);
    for line in 1..4 {
        deleted_then_edited.extend([
            RunUntil(Kind::Apply),
            holon(HolonOp::Edit, line),
            ReleaseKind {
                kind: Kind::Apply,
                fault: Fault::None,
            },
        ]);
    }
    deleted_then_edited.extend([RunUntil(Kind::ApplyDecided), holon(HolonOp::Edit, 4), Rest]);
    let mut nonstop = three_stale();
    nonstop.push(Rest);
    // Both sides edit line 0 and know nothing of the edit of the other one. The
    // user first makes `from` of it, one word at a time.
    let one_line =
        |from: &'static str, outside, in_holon, to: &'static str, copy: Option<&'static str>| {
            let mut steps = if from.starts_with('*') {
                vec![holon(HolonOp::EditBold, 0)]
            } else {
                vec![]
            };
            steps.push(Rest);
            for _ in 1..from.split(' ').count() {
                steps.extend([OPEN, typed(TextOp::Append, 0), SAVE, Rest]);
            }
            steps.extend([
                Extra(E::RememberLines),
                OPEN,
                typed(outside, 0),
                holon(in_holon, 0),
                SAVE,
                Rest,
            ]);
            steps.push(Extra(E::TextIs { from, to }));
            steps.extend(copy.map(|word| Extra(E::OneCopy(word))));
            steps
        };
    let copy = Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. }));
    let no_copy = Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. }));
    let text = |lines| Extra(E::Text { buffer: 0, lines });
    let (plain, with_comma) = (
        "- w1 <<l1>>\n  - w2 <<l2>>\n",
        "- w1, <<l1>>\n  - w2 <<l2>>\n",
    );
    let same_change = vec![
        Rest,
        OPEN,
        text(plain),
        typed(TextOp::Edit, 0),
        SAVE,
        Rest,
        Extra(E::RememberLines),
        OPEN,
        text(plain),
        holon(HolonOp::FirstText, 0),
        SAVE,
        Rest,
        Extra(E::TextIs {
            from: "w4",
            to: "w1",
        }),
    ];
    let same_word_and_more = vec![
        Rest,
        OPEN,
        text(plain),
        typed(TextOp::Edit, 0),
        SAVE,
        Rest,
        Extra(E::RememberLines),
        OPEN,
        text(plain),
        typed(TextOp::Append, 0),
        holon(HolonOp::FirstText, 0),
        holon(HolonOp::Append, 0),
        SAVE,
        Rest,
        Extra(E::TextIs {
            from: "w4",
            to: "w1 w7",
        }),
        Extra(E::OneCopy("w5")),
    ];
    let beside_the_word = vec![
        Rest,
        OPEN,
        text(plain),
        SAVE,
        Rest,
        Extra(E::RememberLines),
        OPEN,
        text(with_comma),
        holon(HolonOp::Edit, 0),
        SAVE,
        Rest,
        Extra(E::TextIs {
            from: "w1",
            to: "w4",
        }),
        Extra(E::OneCopy("w1")),
    ];
    let long = "w1 w4 w5 w6 w7 w8 w9 w10 w11";
    vec![
        (
            "an old text without the last lines is saved after a line of Holon came between them",
            Start::FileOnly,
            vec![
                holon(HolonOp::Edit, 0),
                OPEN,
                Open { buffer: 1 },
                typed_in_1(TextOp::AddBlock(3), 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                Open { buffer: 1 },
                typed_in_1(TextOp::AddBlock(2), 4),
                Holon {
                    op: HolonOp::MoveBlock {
                        n: 3,
                        to: To::Behind,
                    },
                    at: 1,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "both sides add a word, each at its end of one line",
            Start::Both,
            one_line("w1", TextOp::Append, HolonOp::Prepend, "w5 w1 w4", None),
            no_copy,
        ),
        (
            "both sides change another word of one line",
            Start::Both,
            one_line(
                "w1 w4",
                TextOp::EditLast,
                HolonOp::Prepend,
                "w6 w1 w5",
                None,
            ),
            no_copy,
        ),
        (
            "both sides change the same word",
            Start::Both,
            one_line("w1", TextOp::Edit, HolonOp::Edit, "w5", Some("w4")),
            copy,
        ),
        (
            "both sides change the same word of several",
            Start::Both,
            one_line(
                "w1 w4",
                TextOp::EditLast,
                HolonOp::EditLast,
                "w1 w6",
                Some("w5"),
            ),
            copy,
        ),
        (
            "an outside edit deletes the word that Holon changes",
            Start::Both,
            one_line(
                "w1 w4",
                TextOp::CutLast,
                HolonOp::EditLast,
                "w1 w6",
                Some("w1"),
            ),
            copy,
        ),
        (
            "Holon deletes the word that an outside edit changes",
            Start::Both,
            one_line(
                "w1 w4",
                TextOp::EditLast,
                HolonOp::CutLast,
                "w1",
                Some("w5"),
            ),
            copy,
        ),
        (
            "both sides make the same change of a word",
            Start::Both,
            same_change,
            no_copy,
        ),
        (
            "both sides type the same word and another one behind it",
            Start::Both,
            same_word_and_more,
            copy,
        ),
        (
            "an outside edit adds a comma to the word that Holon changes",
            Start::Both,
            beside_the_word,
            copy,
        ),
        (
            "both sides add a word beside a bold part",
            Start::Both,
            one_line(
                "*w4*",
                TextOp::Append,
                HolonOp::Prepend,
                "w6 *w4*",
                Some("w5"),
            ),
            copy,
        ),
        (
            "both sides edit a line that is too long for a merge",
            Start::Both,
            one_line(
                long,
                TextOp::EditLast,
                HolonOp::Prepend,
                "w13 w1 w4 w5 w6 w7 w8 w9 w10 w11",
                Some("w12"),
            ),
            copy,
        ),
        (
            "nonstop typing in Holon on the lines that a take-in changes",
            Start::Both,
            nonstop,
            Want::Nothing,
        ),
        (
            "Holon edits another line during a take-in",
            Start::Both,
            take_in_then(HolonOp::Edit),
            Want::Nothing,
        ),
        (
            "Holon adds a line during a take-in",
            Start::Both,
            take_in_then(HolonOp::AddAfter),
            Want::Nothing,
        ),
        (
            "a take-in, a stop, a store from before the change",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                Rest,
                Crash { back: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the first start after the update",
            Start::Upgraded,
            vec![Rest],
            Want::Nothing,
        ),
        (
            "the look after the Apply fails, then Holon edits a line without an id to a text that the file cannot hold",
            Start::Idless,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Keep),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                holon(HolonOp::EditBad, 2),
                Rest,
            ],
            Want::Has("that the line lives on", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "the look after the Apply fails, then Holon edits a line without an id",
            Start::Idless,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Keep),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                holon(HolonOp::Edit, 2),
                Rest,
            ],
            Want::Has("that the line lives on", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "the look after the Apply fails, then Holon deletes a line without an id",
            Start::Idless,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Keep),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 2),
                Rest,
            ],
            Want::Has("that the line lives on", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "the end of the look after the Apply is not known, then Holon edits a line without an id",
            Start::Idless,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Keep),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::After,
                },
                holon(HolonOp::Edit, 2),
                Rest,
            ],
            Want::Has("that the line lives on", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "the look after the Apply never works, then Holon edits a line without an id",
            Start::Idless,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Keep),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Never,
                },
                holon(HolonOp::Edit, 2),
                Rest,
            ],
            Want::Has("that the line lives on", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "a line without an id that the store has with one, no record",
            Start::Idless,
            vec![Rest],
            Want::Nothing,
        ),
        (
            "a line without an id that the store has with one, a base that is not known",
            Start::IdlessNoBase,
            vec![Rest],
            Want::Nothing,
        ),
        (
            "a program changes a line without its id before the first take-in of a file without a base",
            Start::Idless,
            vec![
                AtOnce,
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Append,
                    at: 2,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program changes a line without its id that Holon edits, before the first take-in",
            Start::Idless,
            vec![
                AtOnce,
                Open { buffer: 1 },
                holon(HolonOp::Edit, 2),
                Type {
                    buffer: 1,
                    op: TextOp::Append,
                    at: 2,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::Edit, 2),
                holon(HolonOp::Edit, 2),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program changes a line with its id before the first take-in, Holon edits another line",
            Start::Both,
            vec![
                AtOnce,
                Open { buffer: 1 },
                holon(HolonOp::Edit, 0),
                Type {
                    buffer: 1,
                    op: TextOp::Append,
                    at: 2,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page cut in a letter, a text of Holon that cannot be written, and an answer that cannot help",
            Start::FileOnly,
            vec![
                CutSlots,
                Open { buffer: 1 },
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                holon(HolonOp::AddAfter, 0),
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page cut in a letter, a text of Holon that cannot be written, and the answer",
            Start::FileOnly,
            vec![
                CutSlots,
                Open { buffer: 1 },
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page cut in a letter, Holon makes its text good before the answer",
            Start::FileOnly,
            vec![
                CutSlots,
                Open { buffer: 1 },
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                holon(HolonOp::Edit, 0),
                holon(HolonOp::AddAfter, 0),
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page cut in a letter, Holon makes its text good after the answer",
            Start::FileOnly,
            vec![
                CutSlots,
                Open { buffer: 1 },
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                holon(HolonOp::AddAfter, 0),
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
                holon(HolonOp::Edit, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon moves a line before the first take-in of a file without its id",
            Start::Idless,
            vec![AtOnce, holon(HolonOp::MoveUnder, 2), Rest],
            Want::Nothing,
        ),
        (
            "Holon moves the line before a line without its id",
            Start::Idless,
            vec![
                AtOnce,
                Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon moves a line before a line without its id, and gives that one a value",
            Start::Idless,
            vec![
                AtOnce,
                Holon {
                    op: HolonOp::Move,
                    at: 3,
                    other: 2,
                },
                holon(HolonOp::SetShown, 3),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon gives a line without its id a value, and moves a line before it",
            Start::Idless,
            vec![
                AtOnce,
                holon(HolonOp::SetShown, 2),
                Holon {
                    op: HolonOp::Move,
                    at: 3,
                    other: 2,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line, its write ends Before, a program saves the file without the line, Holon brings the line back",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Delete, 1),
                RunUntil(Kind::Change),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                },
                typed(TextOp::Delete, 1),
                SAVE,
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line, its write ends Before, a program saves the file without the line, the line stays deleted",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Delete, 1),
                RunUntil(Kind::Change),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                },
                typed(TextOp::Delete, 1),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line, its write ends Never, a program saves the file without the line, Holon brings the line back",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Delete, 1),
                RunUntil(Kind::Change),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Never,
                },
                typed(TextOp::Delete, 1),
                SAVE,
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line, its write ends Never, a program saves the file without the line, the line stays deleted",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Delete, 1),
                RunUntil(Kind::Change),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Never,
                },
                typed(TextOp::Delete, 1),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a line comes back while the folder is gone, and only its deletion is still saved",
            Start::FileOnly,
            vec![
                FolderGone,
                holon(HolonOp::Delete, 0),
                RunUntil(Kind::List),
                holon(HolonOp::BringBack, 0),
                Stop,
                Crash { back: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a line comes back and is in the file, and the store goes back to its deletion",
            Start::FileOnly,
            vec![
                FolderGone,
                holon(HolonOp::Delete, 0),
                RunUntil(Kind::List),
                holon(HolonOp::BringBack, 0),
                Rest,
                Stop,
                Crash { back: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a line comes back before the page is written, and the store goes back to its deletion",
            Start::FileOnly,
            vec![
                holon(HolonOp::Delete, 1),
                RunUntil(Kind::FreeSlot),
                holon(HolonOp::BringBack, 0),
                ReleaseKind {
                    kind: Kind::FreeSlot,
                    fault: Fault::Before,
                },
                Rest,
                Crash { back: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line after a value that the file does not show, a program's edit brings it back",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::SetShown, 2),
                typed(TextOp::Edit, 2),
                SAVE,
                holon(HolonOp::SetUnseen, 2),
                holon(HolonOp::Delete, 2),
                Rest,
            ],
            Want::Has("Overruled(Life)", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "Holon deletes a line with the lines below it after a value that the file shows in part, a program's edit brings one back",
            Start::Both,
            vec![
                holon(HolonOp::MoveUnder, 1),
                Rest,
                OPEN,
                typed(TextOp::SetShown, 1),
                typed(TextOp::Edit, 1),
                SAVE,
                holon(HolonOp::SetPart, 1),
                holon(HolonOp::Delete, 0),
                Rest,
            ],
            Want::Has("Overruled(Life)", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        (
            "a program types over a word where a person deleted the file, and Holon brings the deleted page back",
            Start::Both,
            vec![
                Rest,
                OPEN,
                DeletePage,
                DeleteFile,
                typed(TextOp::Edit, 0),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                PageBack,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the disk cuts the save of an unchanged text, and Holon writes the page over it after a look",
            Start::FileOnly,
            vec![AtOnce, OPEN, CutSlots, RunUntil(Kind::FreeSlot), SAVE, Rest],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon edits a line before the first take-in after the update",
            Start::Upgraded,
            vec![AtOnce, holon(HolonOp::Edit, 0), Rest],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a program changes the file and Holon edits another line before the first take-in after the update",
            Start::Upgraded,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Edit, 1),
                SAVE,
                holon(HolonOp::Edit, 0),
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon deletes a line before the first take-in after the update",
            Start::Upgraded,
            vec![AtOnce, holon(HolonOp::Delete, 1), Rest],
            Want::Nothing,
        ),
        (
            "the store refuses the first take-in, and the user lets Holon write the page",
            Start::Both,
            vec![
                AtOnce,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Settle,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same text again after a take-in with a late View",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Late,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same text again after a crash in its take-in",
            Start::FileOnly,
            vec![
                OPEN,
                typed(TextOp::Title, 0),
                SAVE,
                RunUntil(Kind::Save),
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon edits a line after a take-in whose end is not known, with a base",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 1),
                SAVE,
                RunUntil(Kind::Save),
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop before the write after the first take-in, an older store, and the file saved again",
            Start::Both,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                RunUntil(Kind::Change),
                Crash { back: 1 },
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon edits a line after a take-in whose end is not known",
            Start::FileOnly,
            vec![
                AtOnce,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Save),
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line after a take-in that did not land",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 2),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a line deleted by a take-in with an unknown end, and brought back in Holon",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Delete, 2),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop after the exchange, before the record; the user changes the line of the write",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                RunUntil(Kind::SaveRecords),
                Crash { back: 0 },
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a stop after the exchange, before the record; the user changes another line",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                RunUntil(Kind::SaveRecords),
                Crash { back: 0 },
                OPEN,
                typed(TextOp::Edit, 1),
                SAVE,
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon deletes a line after a take-in that landed with a bad View",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 1),
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon deletes a line after a take-in that landed and a stop",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Save),
                Crash { back: 0 },
                holon(HolonOp::Delete, 1),
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon edits a line between a take-in that landed and its view, and a stop before the save of the store",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 1),
                RunUntil(Kind::Save),
                Crash { back: 0 },
                holon(HolonOp::Edit, 1),
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon edits a line between a take-in that landed and its view, and a stop after the record",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 1),
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::None,
                },
                Crash { back: 0 },
                holon(HolonOp::Edit, 1),
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a second text without the change of the first, both ends not known",
            Start::Both,
            vec![
                OPEN,
                Open { buffer: 1 },
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::After,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon deletes a pasted line after a take-in that landed with a bad View",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Add, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 0),
                Rest,
            ],
            Want::Has("Life", |n| n.what == What::Overruled(Overruled::Life)),
        ),
        (
            "the user deletes three lines, and Holon edits each one while the take-in applies",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 2),
                holon(HolonOp::AddAfter, 3),
                Rest,
                OPEN,
                typed(TextOp::Delete, 4),
                typed(TextOp::Delete, 3),
                typed(TextOp::Delete, 2),
                SAVE,
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 2),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 3),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 4),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Rest,
            ],
            Want::Has("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "a program changes three lines in a slot, and Holon edits each one while the take-in applies",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 2),
                Rest,
                OPEN,
                holon(HolonOp::AddAfter, 3),
                Rest,
                typed(TextOp::Edit, 0),
                typed(TextOp::Edit, 2),
                typed(TextOp::Edit, 3),
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 2),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 3),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the folder of the vault goes and comes back",
            Start::Both,
            vec![
                FolderGone,
                WatchLost,
                ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::None,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "two programs save one file, it comes off, and the older text goes into its slot",
            Start::Both,
            vec![
                OPEN,
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a stop after an edit in Holon whose event is lost, before the first take-in",
            Start::Both,
            vec![AtOnce, holon(HolonOp::Edit, 0), Lose { at: 0 }, Stop, Rest],
            Want::Nothing,
        ),
        (
            "a stop after an edit in Holon whose event is lost",
            Start::Both,
            vec![holon(HolonOp::Edit, 0), Lose { at: 0 }, Stop, Rest],
            Want::Nothing,
        ),
        (
            "Holon edits a line, and an old buffer deletes it with the line below",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                typed(TextOp::Delete, 0),
                SAVE,
                Rest,
                Lines(&["l1"]),
            ],
            Want::Has("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "the store goes back over an edit, and an old buffer deletes the line with the line below",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                OPEN,
                typed(TextOp::Delete, 0),
                Crash { back: 1 },
                SAVE,
                Rest,
                Lines(&["l1"]),
            ],
            Want::Has("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "the process ends right after an answer",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Delete, 0),
                typed(TextOp::Delete, 0),
                SAVE,
                Settle,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer with a pasted copy deletes a line of Holon with a field that no file shows",
            Start::FileOnly,
            vec![
                OPEN,
                holon(HolonOp::AddAfter, 0),
                RunUntil(Kind::LookAtSlot),
                holon(HolonOp::SetHidden, 2),
                typed(TextOp::Paste, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an answer while the folder of the vault is gone",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Delete, 0),
                typed(TextOp::Delete, 0),
                SAVE,
                Settle,
                FolderGone,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an answer while the folder is gone, and then the text changes",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Garble, 0),
                SAVE,
                Settle,
                FolderGone,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                typed(TextOp::Garble, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the read of an answer fails, and the process ends",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Delete, 0),
                typed(TextOp::Delete, 0),
                SAVE,
                Settle,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a line is typed over in a slot, and Holon deletes it and brings it back before the slot is taken in",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                holon(HolonOp::Delete, 1),
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the first read of the slot fails",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 1),
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a late write into a slot, then a save of the page",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a read before a write fails beside a late one",
            Start::Both,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Late,
                },
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the read of a kept copy fails, then the folder goes",
            Start::Both,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                RunUntil(Kind::Apply),
                Release {
                    at: 2,
                    fault: Fault::Before,
                },
                RunUntil(Kind::Read),
                FolderGone,
                Pass { ms: 61_000 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon edits a line between the save of a take-in and its view, and a stop after the record",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Maybe(&ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::None,
                }),
                holon(HolonOp::Edit, 1),
                RunUntil(Kind::SaveRecords),
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::None,
                },
                Crash { back: 0 },
                holon(HolonOp::Edit, 1),
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the first look at a slot hangs, and the user saves the page",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Late,
                },
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Pass { ms: 61_000 },
                Arrived,
                EndLate { at: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the first look at a slot hangs, a program saves into the slot, and the user saves the page",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                typed(TextOp::Edit, 2),
                Late { buffer: 0 },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Late,
                },
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Pass { ms: 61_000 },
                Arrived,
                EndLate { at: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a late word goes into a slot before its later look hangs",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                Rest,
                Open { buffer: 0 },
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Late { buffer: 0 },
                Advance { ms: 1_100 },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a late word goes into a slot whose later look hangs",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                Rest,
                Open { buffer: 0 },
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Advance { ms: 1_100 },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a later look at a slot hangs",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                Rest,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Advance { ms: 1_100 },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a read and a view before the first take-in fail, and the watch is lost",
            Start::Both,
            vec![
                AtOnce,
                ends(0),
                Release {
                    at: 0,
                    fault: Fault::Before,
                },
                WatchLost,
                Release {
                    at: 0,
                    fault: Fault::Before,
                },
                Rest,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the user types over a line and saves while the page is off its path",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                OPEN,
                RunUntil(Kind::Change),
                typed(TextOp::Edit, 1),
                ends(0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the user deletes one section of a page without ids before its first take-in",
            Start::Idless,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Delete, 0),
                SAVE,
                Extra(super::fault_cases::Extra::StoreLinesStay),
                Settle,
                Extra(super::fault_cases::Extra::NoQuestion),
                Rest,
                Extra(super::fault_cases::Extra::Lines(3)),
            ],
            Want::Nothing,
        ),
        (
            "the user empties a page without ids before its first take-in",
            Start::Idless,
            vec![
                AtOnce,
                OPEN,
                Extra(super::fault_cases::Extra::Text {
                    buffer: 0,
                    lines: "",
                }),
                SAVE,
                Extra(super::fault_cases::Extra::AcceptEmpty),
                Rest,
                Extra(super::fault_cases::Extra::Lines(0)),
            ],
            Want::Nothing,
        ),
        (
            "a stop beside the first write, then an edit in Holon while the folder is gone",
            Start::PageOnly,
            vec![
                AtOnce,
                RunUntil(Kind::Change),
                Crash { back: 0 },
                holon(HolonOp::Edit, 0),
                FolderGone,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon changes a word whose write hangs, and a program deletes and makes the file with it",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Hang,
                },
                Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Maybe(&OPEN),
                holon(HolonOp::EditBad, 7),
                Maybe(&Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                }),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the user types over a line, and Holon deletes it and brings it back before the read",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 3),
                holon(HolonOp::BringBack, 0),
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same with a crash after the read that failed",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Crash { back: 0 },
                holon(HolonOp::Delete, 3),
                holon(HolonOp::BringBack, 0),
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "two stops, the first one beside a program that has the page open",
            Start::FileOnly,
            vec![
                holon(HolonOp::Edit, 0),
                Odd(super::case::Odd::PageOpen),
                Stop,
                Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Stop,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the store goes back over a deletion of each line, and the empty page is saved again",
            Start::PageOnly,
            vec![
                AtOnce,
                holon(HolonOp::Delete, 0),
                Rest,
                Crash { back: 1 },
                OPEN,
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the program types over a word and writes again beside its own half save",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 1),
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                typed(TextOp::Edit, 0),
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program writes again beside its own half save, nothing typed since",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 1),
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the page off its path had a word that the saved buffer never read",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                holon(HolonOp::Edit, 2),
                RunUntil(Kind::Change),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer is saved after an exchange that landed, nothing typed",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer is saved after an exchange that landed, another line typed",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer is saved after an exchange that landed, the old word typed again",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Undo { buffer: 1 },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer is saved after an exchange that landed, the file can be read, and a stop",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an exchange does not land, and the program saves the old text again",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                },
                SAVE,
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the same with a stop before the write is repeated",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                Crash { back: 0 },
                SAVE,
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the first look fails beside a page that a program has open, and it saves its old text",
            Start::Idless,
            vec![
                AtOnce,
                Open { buffer: 2 },
                Settle,
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a line typed over in a slot goes from the slot before the core could read it",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                },
                typed(TextOp::Delete, 0),
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the text of a slot is taken in, and the store goes back over it",
            Start::Both,
            vec![
                Open { buffer: 2 },
                holon(HolonOp::MoveUnder, 0),
                RunUntil(Kind::Change),
                Type {
                    buffer: 2,
                    op: TextOp::Title,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Deliver {
                    at: 0,
                    double: false,
                },
                holon(HolonOp::EditBad, 0),
                Maybe(&ReleaseKind {
                    kind: Kind::ApplyDecided,
                    fault: Fault::Before,
                }),
                Crash { back: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an answer comes too late for an edit in Holon, and the store goes back before that edit",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Garble, 0),
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::Keep,
                    fault: Fault::Before,
                },
                holon(HolonOp::SetHidden, 0),
                SAVE,
                Maybe(&ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                }),
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                holon(HolonOp::Edit, 0),
                Settle,
                Crash { back: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "two programs write into one slot, and the second one brings the old line back",
            Start::FileOnly,
            vec![
                Open { buffer: 2 },
                Open { buffer: 1 },
                Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 7,
                    other: 0,
                },
                holon(HolonOp::Delete, 0),
                Settle,
                Type {
                    buffer: 1,
                    op: TextOp::Add,
                    at: 0,
                    other: 0,
                },
                Late { buffer: 2 },
                Late { buffer: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program saves the same broken text after its answer was carried out",
            Start::Both,
            vec![
                Open { buffer: 0 },
                holon(HolonOp::Edit, 0),
                Rest,
                Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 0,
                    other: 0,
                },
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::Keep,
                    fault: Fault::Before,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Settle,
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                holon(HolonOp::SetHidden, 0),
                Stop,
                Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer after a stop beside an open write, both saved texts have the word of Holon",
            Start::Both,
            vec![
                Holon {
                    op: HolonOp::AddAfter,
                    at: 1,
                    other: 0,
                },
                Holon {
                    op: HolonOp::AddAfter,
                    at: 2,
                    other: 0,
                },
                Rest,
                Open { buffer: 0 },
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 0,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 1),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 2),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                ReleaseKind {
                    kind: Kind::ApplyDecided,
                    fault: Fault::Before,
                },
                Rest,
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::AddAfter, 0),
                Stop,
                Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old text brings a deleted line back, and the process ends after its mark",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::Delete, 0),
                Rest,
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Open { buffer: 0 },
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::After,
                },
                Crash { back: 0 },
                Open { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon brings a line back while the page has its text without an id",
            Start::FileOnly,
            vec![
                AtOnce,
                Open { buffer: 1 },
                Settle,
                holon(HolonOp::Delete, 2),
                Type {
                    buffer: 1,
                    op: TextOp::Append,
                    at: 2,
                    other: 0,
                },
                Stop,
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line that the first take-in made, whose Apply has no known end",
            Start::Both,
            vec![
                AtOnce,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::After,
                },
                holon(HolonOp::Delete, 2),
                Rest,
            ],
            Want::Has("Life", |n| n.what == What::Overruled(Overruled::Life)),
        ),
        (
            "a program writes into a slot whose old text is no outline",
            Start::Both,
            vec![
                Open { buffer: 0 },
                holon(HolonOp::Edit, 0),
                Rest,
                Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 0,
                    other: 0,
                },
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::Keep,
                    fault: Fault::Before,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                CutSlots,
                Undo { buffer: 0 },
                Rest,
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a pasted line goes into the page and into a slot, both without its own id",
            Start::FileOnly,
            vec![
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Paste,
                    at: 0,
                    other: 0,
                },
                Late { buffer: 2 },
                Open { buffer: 0 },
                Type {
                    buffer: 2,
                    op: TextOp::Add,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                holon(HolonOp::Edit, 0),
                Late { buffer: 0 },
                holon(HolonOp::Edit, 0),
                Maybe(&ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                }),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program adds a word to a line without an id in a slot",
            Start::Idless,
            vec![
                AtOnce,
                Open { buffer: 0 },
                Type {
                    buffer: 0,
                    op: TextOp::Append,
                    at: 2,
                    other: 0,
                },
                Settle,
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program adds a word to a line to which Holon gave an id after the open, and a write of Holon takes the page off",
            Start::NotesLost,
            vec![
                AtOnce,
                Open { buffer: 2 },
                Settle,
                holon(HolonOp::Edit, 3),
                Deliver {
                    at: 0,
                    double: false,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Type {
                    buffer: 2,
                    op: TextOp::Append,
                    at: 2,
                    other: 0,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                holon(HolonOp::AddAfter, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a buffer from before puts a value back over one that the file does not show",
            Start::NotesLost,
            vec![
                holon(HolonOp::SetPart, 3),
                holon(HolonOp::Edit, 0),
                Rest,
                holon(HolonOp::SetUnseen, 0),
                Open { buffer: 1 },
                Rest,
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon brings a line back that the file still has, and a crash comes before the save",
            Start::FileOnly,
            vec![
                FolderGone,
                holon(HolonOp::Delete, 0),
                Stop,
                holon(HolonOp::BringBack, 0),
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a buffer from before a value shown in part saves over it, beside a line that the format cannot write",
            Start::FileOnly,
            vec![
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::SetPart, 0),
                Open { buffer: 2 },
                Rest,
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the slot folder fails before the first write, and the write fails",
            Start::PageOnly,
            vec![
                AtOnce,
                ReleaseKind {
                    kind: Kind::FreeSlot,
                    fault: Fault::Before,
                },
                Maybe(&ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                }),
                Rest,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page file with a second name is written twice, and a program saves into it",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                holon(HolonOp::Edit, 0),
                Rest,
                Odd(super::case::Odd::SecondName),
                holon(HolonOp::Edit, 0),
                Rest,
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                Rest,
            ],
            Want::Lacks("SecondNameOfSlot", is_second_name),
        ),
        (
            "a late word goes into a page file with a second name, and a crash after its exchange",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                OPEN,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Crash { back: 0 },
                Rest,
            ],
            Want::Lacks("SecondNameOfSlot", is_second_name),
        ),
        (
            "another program puts a file with two names into a slot",
            Start::FileOnly,
            vec![
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Odd(super::case::Odd::Planted),
                Rest,
            ],
            Want::Stays("SecondNameOfSlot", is_second_name),
        ),
        (
            "another program puts a file with two names into a slot, then a crash",
            Start::FileOnly,
            vec![
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::LookAtSlot),
                Odd(super::case::Odd::Planted),
                Crash { back: 0 },
                Rest,
            ],
            Want::Stays("SecondNameOfSlot", is_second_name),
        ),
        (
            "the removal of a slot fails",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                Rest,
                holon(HolonOp::Edit, 0),
                Rest,
                Advance { ms: 600_100 },
                ends(1),
                ends(1),
                Maybe(&Release {
                    at: 0,
                    fault: Fault::Before,
                }),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the folder goes in a take-in whose end is not known",
            Start::Both,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                FolderGone,
                ends(0),
                ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                },
                Maybe(&ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                }),
                Rest,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the folder goes after a save of the records that failed",
            Start::Both,
            vec![
                AtOnce,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Before,
                },
                RunUntil(Kind::List),
                holon(HolonOp::Edit, 0),
                FolderGone,
                Maybe(&RunUntil(Kind::Change)),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the user takes each line out of the file",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Delete, 0),
                typed(TextOp::Delete, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the user saves an old buffer before the core knows that a line of Holon is in the file",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::AddAfter, 1),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::After,
                },
                typed(TextOp::Edit, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the folder of the vault goes, and the next listing hangs",
            Start::Both,
            vec![
                FolderGone,
                WatchLost,
                ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::None,
                },
                ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Hang,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a late write into a slot between the halves of another save",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::DeleteCreate,
                },
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Finish { buffer: 1 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the user deletes the file while a write is open",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                DeleteFile,
                Rest,
            ],
            Want::Stays("that the page has no file", gone_with_news),
        ),
        (
            "Holon takes its last word back, then the user deletes the file while that write is open",
            Start::Both,
            vec![
                holon(HolonOp::Append, 0),
                Settle,
                holon(HolonOp::CutLast, 0),
                RunUntil(Kind::Change),
                DeleteFile,
                Rest,
            ],
            Want::Stays("that the page has no file", gone_with_news),
        ),
        (
            "a program saves its old text while a write runs, the user deletes the file, the program saves it again",
            Start::Both,
            save_delete_save(false, false),
            Want::Nothing,
        ),
        (
            "another program saves while a write runs, the user deletes the file, a program that never read the word of Holon saves its old text",
            Start::Both,
            save_delete_save(true, false),
            Want::Nothing,
        ),
        (
            "a program reads a word of Holon, types over it and saves while a write runs, the user deletes the file, the program saves again",
            Start::Both,
            save_delete_save(false, true),
            Want::Nothing,
        ),
        (
            "a program saves its older text without a pasted copy of a task, then Holon sets another task on the line",
            Start::Both,
            vec![
                holon(HolonOp::SetShown, 0),
                Rest,
                OPEN,
                typed(TextOp::Edit, 1),
                SAVE,
                ReleaseKind {
                    kind: Kind::Follow,
                    fault: Fault::Before,
                },
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Paste,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                SAVE,
                holon(HolonOp::SetShown, 0),
                FolderGone,
            ],
            Want::Nothing,
        ),
        (
            "the user deletes three lines and edits one, and Holon edits each one while the take-in applies",
            Start::Both,
            deleted_then_edited,
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a program empties the page before its first take-in, and writes it later",
            Start::Both,
            vec![
                AtOnce,
                OPEN,
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Save),
                Finish { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon changes a line again, and two programs save their old texts of it",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                Open { buffer: 1 },
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program writes into a slot whose old text can be read",
            Start::Both,
            vec![
                Open { buffer: 0 },
                holon(HolonOp::Edit, 0),
                Rest,
                Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Late { buffer: 0 },
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon brings a line back that the file still has, and a crash comes after the save",
            Start::FileOnly,
            vec![
                FolderGone,
                holon(HolonOp::Delete, 0),
                Stop,
                holon(HolonOp::BringBack, 0),
                Stop,
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a second name on the file that came off, a crash, and a look at the slot hangs",
            Start::NotesLost,
            vec![
                Odd(super::case::Odd::SecondName),
                Crash { back: 0 },
                Release {
                    at: 1,
                    fault: Fault::None,
                },
                Release {
                    at: 0,
                    fault: Fault::Before,
                },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page cut in a letter comes off before it is read",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Add, 3),
                SAVE,
                RunUntil(Kind::Change),
                typed(TextOp::Edit, 0),
                CutSlots,
                Late { buffer: 0 },
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the user makes a line that Holon changed anew, without its id",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::SetShown, 0),
                typed(TextOp::StripId, 0),
                typed(TextOp::Append, 0),
                SAVE,
                Rest,
            ],
            Want::Has("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "Holon brings a line back, and the process ends before a save of the store",
            Start::Both,
            vec![
                holon(HolonOp::Delete, 0),
                Rest,
                holon(HolonOp::BringBack, 0),
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line and brings it back",
            Start::Both,
            vec![
                holon(HolonOp::Delete, 0),
                Rest,
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon edits a line, a stop, and an old buffer is saved unchanged",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::PageOpen),
                OPEN,
                holon(HolonOp::Edit, 0),
                Stop,
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop before the first listing, and the page has no file",
            Start::PageOnly,
            vec![AtOnce, holon(HolonOp::Edit, 0), Stop, Rest],
            Want::Nothing,
        ),
        (
            "the user deletes a parent line and keeps its child",
            Start::Both,
            vec![OPEN, typed(TextOp::Unwrap, 0), SAVE, Rest],
            Want::Nothing,
        ),
        (
            "the user deletes a parent line and keeps its child; Holon edited the child",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Unwrap, 0),
                holon(HolonOp::Edit, 1),
                SAVE,
                Rest,
            ],
            Want::Lacks("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "the file moves A below B while Holon moves B below A",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 0),
                Rest,
                OPEN,
                typed(TextOp::MoveUnder, 0),
                holon(HolonOp::MoveUnder, 2),
                SAVE,
                Rest,
            ],
            Want::Has("Overruled(Place)", |n| {
                n.what == What::Overruled(Overruled::Place)
            }),
        ),
        (
            "the store goes back while the file rests",
            Start::Both,
            vec![holon(HolonOp::Edit, 0), Rest, Crash { back: 1 }, Rest],
            Want::Nothing,
        ),
        (
            "a line NotHeld by the store after it went back, then Holon edits the page",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 0),
                Rest,
                Crash { back: 1 },
                holon(HolonOp::Edit, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line; the same text without an id at its place in an old buffer",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Delete, 1),
                Rest,
                typed(TextOp::StripId, 1),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon moves a line; the same text without an id at its place in an old buffer",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 0),
                Rest,
                OPEN,
                Holon {
                    op: HolonOp::Move,
                    at: 2,
                    other: 2,
                },
                Rest,
                typed(TextOp::StripId, 2),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an open write saved, a stop before the exchange, a word added to another line",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                Crash { back: 0 },
                typed(TextOp::Append, 1),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an open write saved, a stop before the exchange, a word added to the same line",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                Crash { back: 0 },
                typed(TextOp::Append, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes the parent of a new file line",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::AddChild, 0),
                holon(HolonOp::Delete, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes the earlier neighbour of a new file line",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Add, 2),
                holon(HolonOp::Delete, 1),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a slot text lacks a line, then the same slot again with it",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Delete, 1),
                Late { buffer: 0 },
                Undo { buffer: 0 },
                Late { buffer: 0 },
                Rest,
            ],
            Want::Lacks("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "a slot text that does not parse",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Garble, 0),
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a slot text cut in a letter",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                CutSlots,
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an answer on old versions, then on the new ones, choice 0",
            Start::Both,
            late_answer(0),
            Want::Nothing,
        ),
        (
            "an answer on old versions, then on the new ones, choice 1",
            Start::Both,
            late_answer(1),
            Want::Nothing,
        ),
        (
            "an editor leaves the page cut in a letter",
            Start::Both,
            vec![OPEN, typed(TextOp::Edit, 0), CutSlots, SAVE, Rest],
            Want::Nothing,
        ),
        (
            "an editor leaves the page cut in a letter, then saves the whole text",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                CutSlots,
                SAVE,
                Settle,
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a save by rename, then a late write of the other program, whose file has no name",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                OPEN,
                holon(HolonOp::Edit, 0),
                typed(TextOp::Paste, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::Rename,
                },
                Late { buffer: 0 },
            ],
            Want::Nothing,
        ),
        (
            "the page is deleted by the first half of a save while the core runs",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                Save {
                    buffer: 1,
                    how: SaveHow::DeleteCreate,
                },
                Settle,
            ],
            Want::Nothing,
        ),
        (
            "a stop in the middle of a write that is cut in a letter",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                CutSlots,
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the store refuses a take-in",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the store refuses the text of a slot",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Edit, 1),
                Late { buffer: 0 },
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program still has the page open at the exchange and saves then",
            Start::Both,
            vec![
                OPEN,
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                RunUntil(Kind::SaveRecords),
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a page the format cannot write",
            Start::Both,
            vec![holon(HolonOp::EditBad, 0), Rest],
            Want::Nothing,
        ),
        (
            "a PutBack, then the user edits that line in the file",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 1),
                typed(TextOp::Delete, 1),
                SAVE,
                Rest,
                OPEN,
                typed(TextOp::Append, 1),
                SAVE,
                Rest,
            ],
            Want::Ends("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "both sides edit one line: the merge loser goes to a copy",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop after a take-in made a new line, before its record",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Add, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                RunUntil(Kind::SaveRecords),
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop after the exchange, before the record; the user types the line again",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                RunUntil(Kind::SaveRecords),
                Crash { back: 0 },
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Retype,
                    at: 2,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a store save in a write hangs and ends after the deadline and a user save",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::Late,
                },
                Advance { ms: 600_100 },
                typed(TextOp::Edit, 1),
                SAVE,
                EndLate { at: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a save during a take-in, its look ends before the apply",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                RunUntil(Kind::Apply),
                typed(TextOp::Edit, 1),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::None,
                },
                RunUntil(Kind::Apply),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a write of the file is parked over its time limit and a user save",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::FreeSlot,
                    fault: Fault::Late,
                },
                Advance { ms: 10_100 },
                typed(TextOp::Edit, 1),
                SAVE,
                EndLate { at: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an apply whose end is not known wrote nothing, and no other event comes",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a read hangs, then a save in the editor",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Hang,
                },
                typed(TextOp::Edit, 1),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop with an open write, and the first read comes back after ten minutes",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                Crash { back: 0 },
                Advance { ms: 600_100 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same text saved again into a slot while its read is late",
            Start::Both,
            slot_read_late,
            Want::Nothing,
        ),
        (
            "a stop with an open write, one look ends, ten minutes, then an edit",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0),
                Deliver {
                    at: 0,
                    double: false,
                },
                ends(1),
                ends(2),
                ends(0),
                ends(0),
                ends(0),
                ends(0),
                Crash { back: 0 },
                ends(2),
                Advance { ms: 600_100 },
                holon(HolonOp::Edit, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a late save of a line that Holon changed before the last rest",
            Start::FileOnly,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Settle,
                typed(TextOp::Edit, 1),
                Rest,
                Late { buffer: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "both sides change the title",
            Start::Both,
            vec![
                holon(HolonOp::Title, 0),
                Rest,
                OPEN,
                typed(TextOp::Title, 0),
                SAVE,
                Rest,
                OPEN,
                typed(TextOp::Title, 0),
                holon(HolonOp::Title, 0),
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the store goes back, Holon edits the page, and the program stops",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 0),
                Rest,
                Crash { back: 1 },
                holon(HolonOp::Edit, 0),
                Stop,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line of a write whose end is not known",
            Start::FileOnly,
            vec![
                holon(HolonOp::AddAfter, 2),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Late,
                },
                holon(HolonOp::Delete, 3),
                Advance { ms: 60_100 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop right after an edit in Holon",
            Start::Both,
            vec![holon(HolonOp::Edit, 0), Stop, Rest],
            Want::Nothing,
        ),
        (
            "a stop beside an open write",
            Start::Both,
            vec![holon(HolonOp::Edit, 0), RunUntil(Kind::Change), Stop, Rest],
            Want::Nothing,
        ),
        (
            "the user closes a notice while a job makes a new one about its line",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 1),
                typed(TextOp::Delete, 1),
                SAVE,
                Rest,
                OPEN,
                holon(HolonOp::Edit, 1),
                typed(TextOp::Delete, 1),
                SAVE,
                RunUntil(Kind::View),
                Close { at: 0 },
                Rest,
            ],
            Want::Stays("PutBack", |n| n.what == What::PutBack),
        ),
        (
            "a line typed over in a slot comes back in Holon, and Holon types over the typing that arrived",
            Start::Both,
            [
                super::fault_cases::first_slot_saved_last(2, 0),
                vec![
                    holon(HolonOp::Delete, 2),
                    Deliver {
                        at: 0,
                        double: false,
                    },
                    holon(HolonOp::BringBack, 0),
                    Stop,
                    holon(HolonOp::EditBold, 2),
                    FolderGone,
                    Rest,
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a value that the file shows in part, a deletion and a crash",
            Start::FileOnly,
            vec![
                OPEN,
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Settle,
                holon(HolonOp::SetPart, 4),
                holon(HolonOp::Delete, 3),
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the store with the value is saved before the deletion",
            Start::FileOnly,
            vec![
                holon(HolonOp::SetPart, 4),
                Settle,
                Extra(super::fault_cases::Extra::StoreSaved),
                holon(HolonOp::Delete, 3),
                Crash { back: 0 },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the other slot ends while the job of the later slot hangs",
            Start::Both,
            [
                super::fault_cases::first_slot_saved_last(1, 310_000),
                vec![RunUntil(Kind::Read), Advance { ms: 600_100 }, Rest],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a shown value and a line that only the older store has",
            Start::FileOnly,
            vec![
                holon(HolonOp::SetShown, 0),
                Open { buffer: 1 },
                holon(HolonOp::AddAfter, 0),
                Rest,
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Settle,
                Crash { back: 1 },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "two saves of a buffer from before a value shown in part, beside a line that the format cannot write",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::SetPart, 0),
                Rest,
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::Edit, 1),
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Stays("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the same, and the other line cannot be written",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::SetPart, 0),
                Rest,
                holon(HolonOp::EditBad, 1),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the program read the value and took it out",
            Start::FileOnly,
            vec![
                holon(HolonOp::SetPart, 0),
                Rest,
                Open { buffer: 1 },
                holon(HolonOp::EditBad, 0),
                Extra(super::fault_cases::Extra::Text {
                    buffer: 1,
                    lines: "- w1 <<l1>>\n  - w2 <<l2>>\n- w3 <<line-be6350e28fc068cb1c4d76303c9d3b5e>>\n",
                }),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Stays("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the same, and the program typed another value",
            Start::FileOnly,
            vec![
                holon(HolonOp::SetPart, 0),
                Rest,
                Open { buffer: 1 },
                holon(HolonOp::EditBad, 0),
                Type {
                    buffer: 1,
                    op: TextOp::SetShown,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Stays("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the same with a rest between the saves",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::SetPart, 0),
                Rest,
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the page can be written",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::SetPart, 0),
                Rest,
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same with a value that is shown in full",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::SetShown, 0),
                Rest,
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the later text lacks the line",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                holon(HolonOp::SetPart, 0),
                Rest,
                holon(HolonOp::EditBad, 0),
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Delete,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer saves without a line that it never read, after Holon typed over the other line with its word",
            Start::Idless,
            vec![
                Open { buffer: 0 },
                Open { buffer: 2 },
                typed(TextOp::Retype, 4),
                Undo { buffer: 0 },
                Undo { buffer: 0 },
                SAVE,
                Holon {
                    op: HolonOp::Move,
                    at: 2,
                    other: 2,
                },
                Settle,
                holon(HolonOp::EditBold, 2),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
            ],
            Want::Nothing,
        ),
        (
            "an old buffer saves without a line that it never read, then Holon types over the other line with its word",
            Start::Idless,
            vec![
                Open { buffer: 0 },
                Open { buffer: 2 },
                typed(TextOp::Retype, 4),
                Undo { buffer: 0 },
                Undo { buffer: 0 },
                SAVE,
                Holon {
                    op: HolonOp::Move,
                    at: 2,
                    other: 2,
                },
                Settle,
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::EditBold, 2),
            ],
            Want::Nothing,
        ),
        (
            "a cut save, saved again whole by two programs, then an answer puts the file aside",
            Start::FileOnly,
            vec![
                // The org form opens no text that is no outline.
                Extra(super::fault_cases::Extra::OnlyOutline),
                Open { buffer: 0 },
                typed(TextOp::Garble, 0),
                CutSlots,
                SAVE,
                CutSlots,
                Open { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Open { buffer: 0 },
                SAVE,
            ],
            Want::Nothing,
        ),
        (
            "the end of the first write hangs, a program saves the text of this write over a save of another program: it puts nothing back",
            Start::PageOnly,
            vec![
                AtOnce,
                RunUntil(Kind::Change),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Hang,
                },
                holon(HolonOp::Edit, 0),
                Open { buffer: 1 },
                Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                OPEN,
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::Edit, 0),
                SAVE,
            ],
            Want::Nothing,
        ),
        (
            "an older store, Holon deletes its lines before the first take-in: they do not come back",
            Start::PageOnly,
            vec![
                AtOnce,
                holon(HolonOp::SetTask, 0),
                Release {
                    at: 1,
                    fault: Fault::None,
                },
                Crash { back: 1 },
                holon(HolonOp::Delete, 0),
                Rest,
                Open { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
            ],
            Want::Nothing,
        ),
        (
            "an older store, Holon deletes one of its lines before the first take-in: it does not come back",
            Start::PageOnly,
            vec![
                AtOnce,
                holon(HolonOp::SetTask, 0),
                Release {
                    at: 1,
                    fault: Fault::None,
                },
                Crash { back: 1 },
                holon(HolonOp::Delete, 1),
                Rest,
                Open { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
            ],
            Want::Nothing,
        ),
        (
            "an older store, Holon sets a value of its line that the file lacks, and a program saves before a rest",
            Start::Both,
            vec![
                AtOnce,
                holon(HolonOp::AddAfter, 0),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::None,
                },
                holon(HolonOp::SetTask, 0),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::None,
                },
                Crash { back: 1 },
                holon(HolonOp::SetTask, 2),
                Open { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an older store, Holon edits the text of its line that the file lacks, and a program saves before a rest",
            Start::Both,
            vec![
                AtOnce,
                holon(HolonOp::AddAfter, 0),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::None,
                },
                holon(HolonOp::SetTask, 0),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::None,
                },
                Crash { back: 1 },
                holon(HolonOp::Edit, 2),
                Open { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a cut takes a line off the page, and Holon sets a hidden value on it before the core reads",
            Start::Both,
            cut_then(
                false,
                vec![
                    holon(HolonOp::SetShown, 0),
                    SAVE,
                    holon(HolonOp::SetHidden, 2),
                ],
            ),
            Want::Nothing,
        ),
        (
            "a cut takes a line off the page, Holon sets a hidden value on it, then the program saves the cut text",
            Start::Both,
            cut_then(false, vec![holon(HolonOp::SetHidden, 2), SAVE]),
            Want::Nothing,
        ),
        (
            "a cut takes a line off the page, and Holon sets a hidden value on a line that stays",
            Start::Both,
            cut_then(false, vec![SAVE, holon(HolonOp::SetHidden, 1)]),
            Want::Nothing,
        ),
        (
            "a cut takes a line off the page, a whole save brings it back, and its hidden value stands",
            Start::Both,
            cut_then(
                true,
                vec![
                    SAVE,
                    holon(HolonOp::SetHidden, 2),
                    Save {
                        buffer: 2,
                        how: SaveHow::InPlace,
                    },
                ],
            ),
            Want::Nothing,
        ),
        (
            "an unchanged second half lands in the slot that has its line already",
            Start::Both,
            vec![
                AtOnce,
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Rest,
                Open { buffer: 2 },
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                holon(HolonOp::Edit, 2),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                RunUntil(Kind::LookAtSlot),
            ],
            Want::Nothing,
        ),
        (
            "a program takes back its late word of a line without the id after a crash",
            Start::Both,
            undone_bare_word(true),
            Want::Nothing,
        ),
        (
            "the same, without the second program: its word stands in a new line",
            Start::Both,
            undone_bare_word(false),
            Want::Nothing,
        ),
        (
            "a late word of a line without the id stands on a line of its own, no page save",
            Start::Both,
            late_word_on_its_own_line(),
            Want::Nothing,
        ),
        (
            "a program saves the page over the word that both read, the other one takes its word back and saves the page",
            Start::Both,
            [
                two_late_words(2),
                vec![
                    SAVE,
                    Undo { buffer: 1 },
                    Maybe(&ReleaseKind {
                        kind: Kind::List,
                        fault: Fault::Before,
                    }),
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "R2SAVED 1: a late word, a second one, then the page is saved with the first one again",
            Start::Both,
            [late_twice(), vec![Undo { buffer: 0 }, SAVE, Rest]].concat(),
            Want::Nothing,
        ),
        (
            "R2SAVED 2: the same, and another program saves the page as it is",
            Start::Both,
            [
                late_twice(),
                vec![
                    Open { buffer: 1 },
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                    Rest,
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "R2SAVED 3: a late word, then the page is saved with the old text of the slot over a word of Holon",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 2),
                Settle,
                typed(TextOp::Edit, 2),
                Late { buffer: 0 },
                Undo { buffer: 0 },
                SAVE,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "R2SAVED 6: a program deletes a line late: it stays, and a notice names it",
            Start::Both,
            late_deletion(),
            Want::Stays("LinesStay", |n| {
                super::notices::lines_stay(n).is_some_and(|l| l.len() == 1)
            }),
        ),
        (
            "R2SAVED 7: the same, then the person deletes the line in the page",
            Start::Both,
            [
                late_deletion(),
                vec![OPEN, typed(TextOp::Delete, 1), SAVE, Rest],
            ]
            .concat(),
            Want::Ends("LinesStay", |n| super::notices::lines_stay(n).is_some()),
        ),
        (
            "R2SAVED 6: the same, then the person closes the notice",
            Start::Both,
            [late_deletion(), vec![Close { at: 0 }, Rest]].concat(),
            Want::Ends("LinesStay", |n| super::notices::lines_stay(n).is_some()),
        ),
        (
            "a person takes a word back in the page while a slot with it writes the store",
            Start::Both,
            [late_in_the_window(), vec![Undo { buffer: 0 }, SAVE, Rest]].concat(),
            Want::Stays("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a person takes a word back in the page while a slot with it writes the store, then a stop",
            Start::Both,
            [
                late_in_the_window(),
                vec![
                    Undo { buffer: 0 },
                    SAVE,
                    ReleaseKind {
                        kind: Kind::Apply,
                        fault: Fault::None,
                    },
                    Crash { back: 0 },
                    Rest,
                ],
            ]
            .concat(),
            Want::Stays("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a person takes a word back in the page while a slot with it writes the store, and a stop after the copy",
            Start::Both,
            [
                late_in_the_window(),
                vec![
                    Undo { buffer: 0 },
                    SAVE,
                    ReleaseKind {
                        kind: Kind::Keep,
                        fault: Fault::None,
                    },
                    Crash { back: 0 },
                    Rest,
                ],
            ]
            .concat(),
            Want::Stays("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "another program saves the page as it is while a slot writes the store",
            Start::Both,
            [
                late_in_the_window(),
                vec![
                    Open { buffer: 1 },
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                    Rest,
                ],
            ]
            .concat(),
            Want::Stays("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "another program saves the page as it is while a slot writes the store, and a stop after the copy",
            Start::Both,
            [
                late_in_the_window(),
                vec![
                    Open { buffer: 1 },
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                    ReleaseKind {
                        kind: Kind::Keep,
                        fault: Fault::None,
                    },
                    Crash { back: 0 },
                    Rest,
                ],
            ]
            .concat(),
            Want::Stays("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "nobody saves the page while a slot writes the store",
            Start::Both,
            [late_in_the_window(), vec![Rest]].concat(),
            Want::Lacks("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a person saves a third word in the page while a slot writes the store",
            Start::Both,
            [
                late_in_the_window(),
                vec![typed(TextOp::Edit, 2), SAVE, Rest],
            ]
            .concat(),
            Want::Stays("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a person saves the word of the slot in the page too while the slot writes the store",
            Start::Both,
            [late_in_the_window(), vec![SAVE, Rest]].concat(),
            Want::Lacks("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a line that a late slot text lacks stays, and the page is saved while the slot writes the store",
            Start::Both,
            {
                let mut steps = late_in_the_window();
                let late = steps.len() - 3;
                steps.insert(late, typed(TextOp::Delete, 1));
                steps.extend([
                    Open { buffer: 1 },
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                    Rest,
                ]);
                steps
            },
            Want::Stays("LinesStay", |n| super::notices::lines_stay(n).is_some()),
        ),
        (
            "a program saves a word late over the line it read, saves the page, takes the word back and saves late again",
            Start::Both,
            [
                two_late_words(0)[1..].to_vec(),
                vec![
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                    Undo { buffer: 1 },
                    Late { buffer: 1 },
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a program saves the page over a line that Holon deleted, Holon brings it back and moves it after a slot came in",
            Start::Both,
            [
                late_words_after(310_000),
                vec![
                    holon(HolonOp::Delete, 2),
                    SAVE,
                    SAVE,
                    holon(HolonOp::BringBack, 0),
                    ReleaseKind {
                        kind: Kind::List,
                        fault: Fault::Before,
                    },
                    Action::Holon {
                        op: HolonOp::Move,
                        at: 0,
                        other: 2,
                    },
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a program saves a word late over a line of Holon, Holon deletes the line and brings it back before the slot is read",
            Start::Both,
            [
                two_late_words(2)[1..].to_vec(),
                vec![
                    holon(HolonOp::Delete, 2),
                    Stop,
                    holon(HolonOp::Edit, 0),
                    holon(HolonOp::BringBack, 0),
                    holon(HolonOp::EditBad, 0),
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a program saves the page over the word that both read, and a third one saves its text from the open again",
            Start::Both,
            [
                two_late_words(2),
                vec![
                    Open { buffer: 2 },
                    Save {
                        buffer: 1,
                        how: SaveHow::InPlace,
                    },
                    Maybe(&RunUntil(Kind::List)),
                    Save {
                        buffer: 2,
                        how: SaveHow::InPlace,
                    },
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a program saves the text of its open over a word that another one saved late into its slot",
            Start::FileOnly,
            vec![
                holon(HolonOp::AddAfter, 0),
                Deliver {
                    at: 0,
                    double: false,
                },
                Open { buffer: 2 },
                Release {
                    at: 2,
                    fault: Fault::Before,
                },
                Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                holon(HolonOp::EditBold, 3),
                OPEN,
                CutSlots,
                Maybe(&ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                }),
                Late { buffer: 2 },
                SAVE,
                Rest,
                Late { buffer: 2 },
            ],
            Want::Nothing,
        ),
        // The user answers on a page that no reader takes; the first call of
        // the job of the answer is its read.
        (
            "the program empties the page for its save of the same text while the answer reads",
            Start::FileOnly,
            [
                answered_garble(),
                vec![
                    Save {
                        buffer: 0,
                        how: SaveHow::EmptyThenWrite,
                    },
                    ends(0),
                    Finish { buffer: 0 },
                    Rest,
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "the program saves another text while the answer reads",
            Start::FileOnly,
            [
                answered_garble(),
                vec![typed(TextOp::Garble, 0), SAVE, ends(0), Rest],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a store call of the answer fails, and a crash forgets the answer",
            Start::FileOnly,
            [
                answered_garble(),
                vec![
                    ends(0),
                    Release {
                        at: 0,
                        fault: Fault::Before,
                    },
                    Crash { back: 0 },
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a program takes its saved word back and saves late into a slot",
            Start::Both,
            [
                fault_of(Kind::Follow, Fault::Before),
                vec![
                    Undo { buffer: 0 },
                    holon(HolonOp::Edit, 2),
                    RunUntil(Kind::LookAtSlot),
                    Late { buffer: 0 },
                    Rest,
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "the person accepts the removal between the halves of a save",
            Start::FileOnly,
            vec![
                Open { buffer: 2 },
                holon(HolonOp::SetHidden, 0),
                Rest,
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                // Runs the core past the listing, then to rest; the second half
                // of the save waits.
                Maybe(&ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                }),
                Maybe(&ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                }),
                Answer {
                    at: 0,
                    pick: 2,
                    agent: false,
                    old: false,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and Holon reads the save in place before the file is emptied",
            Start::FileOnly,
            vec![
                OPEN,
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Garble,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Settle,
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
            ],
            Want::Nothing,
        ),
        (
            "a program saves in place, then empties the file, and another save puts its own file at the path",
            Start::FileOnly,
            vec![
                OPEN,
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Garble,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
            ],
            Want::Nothing,
        ),
        (
            "the answer RewriteFromStore comes while a save of the asked text is in two halves",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Open { buffer: 1 },
                Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                DamageRows(0),
            ],
            Want::Nothing,
        ),
        (
            "the answer RewriteFromStore comes while a save of the asked text by empty-then-write is in two halves",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
            ],
            Want::Nothing,
        ),
        (
            "a job of the answer RewriteFromStore ends without an effect on the emptied page, then the second half writes the asked text",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Edit, 0),
                SAVE,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Before,
                },
            ],
            Want::Nothing,
        ),
        (
            "a program that read the emptied page types a title and saves it over the second half",
            Start::Both,
            vec![
                OPEN,
                holon(HolonOp::Edit, 0),
                Rest,
                typed(TextOp::Garble, 0),
                Late { buffer: 0 },
                Advance { ms: 600100 },
                ReleaseKind {
                    kind: Kind::Keep,
                    fault: Fault::Before,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Open { buffer: 2 },
                Finish { buffer: 0 },
                Type {
                    buffer: 2,
                    op: TextOp::Title,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                holon(HolonOp::SetPart, 0),
                Undo { buffer: 0 },
            ],
            Want::Nothing,
        ),
        (
            "a program writes a text without the title line over a text with it and with a line that org cannot hold",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::Garble, 0),
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Open { buffer: 2 },
                Finish { buffer: 0 },
                Type {
                    buffer: 2,
                    op: TextOp::Add,
                    at: 0,
                    other: 0,
                },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
            ],
            Want::Nothing,
        ),
        (
            "the answer RewriteFromStore puts a text aside, and a save of it again is cut in a letter",
            Start::Both,
            saved_again_after_answer(true),
            Want::Nothing,
        ),
        (
            "the disk cuts the typed word of a save, and a later answer puts aside the cut text",
            Start::Both,
            vec![
                AtOnce,
                Maybe(&DeleteFile),
                Maybe(&DeleteFile),
                OPEN,
                Stop,
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::SetTask, 0),
                Maybe(&Finish { buffer: 0 }),
                Maybe(&Finish { buffer: 0 }),
                OPEN,
                Maybe(&Finish { buffer: 0 }),
                OPEN,
                CutSlots,
                Maybe(&EndLate { at: 0 }),
                Odd(super::case::Odd::SecondName),
                Late { buffer: 0 },
                Maybe(&DeleteFile),
                Maybe(&DeleteFile),
                CutSlots,
                Maybe(&DeleteFile),
                Deliver {
                    at: 2,
                    double: false,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Maybe(&EndLate { at: 1 }),
                Deliver {
                    at: 0,
                    double: false,
                },
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Holon {
                    op: HolonOp::EditBold,
                    at: 5,
                    other: 1,
                },
                Advance { ms: 5100 },
                Release {
                    at: 2,
                    fault: Fault::None,
                },
                Open { buffer: 1 },
                DamageRows(3),
                Deliver {
                    at: 3,
                    double: false,
                },
                Maybe(&RunUntil(Kind::FreeSlot)),
                Maybe(&Lose { at: 1 }),
                Maybe(&ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::Before,
                }),
                Maybe(&Deliver {
                    at: 3,
                    double: true,
                }),
                Maybe(&Release {
                    at: 2,
                    fault: Fault::None,
                }),
                Answer {
                    at: 3,
                    pick: 2,
                    agent: false,
                    old: false,
                },
                Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Deliver {
                    at: 0,
                    double: false,
                },
                Release {
                    at: 0,
                    fault: Fault::Before,
                },
                Type {
                    buffer: 1,
                    op: TextOp::Add,
                    at: 1,
                    other: 1,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the answer RewriteFromStore puts a text aside, and a save of it again is whole",
            Start::Both,
            saved_again_after_answer(false),
            Want::Nothing,
        ),
        (
            "a look at a slot hangs after a read of the slot failed, with one call more before it",
            Start::Both,
            hung_look_then_late_save(true, true),
            Want::Nothing,
        ),
        (
            "a look at the slot of a write-out hangs, and an old window saves into the slot after it",
            Start::Both,
            hung_look_then_late_save(false, false),
            Want::Nothing,
        ),
        (
            "a look at the slot of a write-out hangs, with one call more before it",
            Start::Both,
            hung_look_then_late_save(false, true),
            Want::Nothing,
        ),
        (
            "a look at a slot hangs after a read of the slot failed, and the slot is taken in after the rest",
            Start::Both,
            [
                fault_of(Kind::ReadSlot, Fault::Before),
                vec![
                    Rest,
                    OPEN,
                    holon(HolonOp::Edit, 0),
                    Rest,
                    typed(TextOp::Append, 1),
                    Late { buffer: 0 },
                    Advance { ms: 300_100 },
                    ReleaseKind {
                        kind: Kind::LookAtSlot,
                        fault: Fault::Hang,
                    },
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "the same, and the program types a word before the save",
            Start::PageOnly,
            vec![
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Delete, 0),
                OPEN,
                typed(TextOp::Garble, 0),
                Deliver {
                    at: 0,
                    double: false,
                },
                Release {
                    at: 1,
                    fault: Fault::None,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Stop,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes the lines, and a program saves the old text in two halves with a stop between",
            Start::PageOnly,
            vec![
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::Delete, 0),
                OPEN,
                Deliver {
                    at: 0,
                    double: false,
                },
                Release {
                    at: 1,
                    fault: Fault::None,
                },
                Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Stop,
            ],
            Want::Nothing,
        ),
        (
            "a program saves a title late into its slot, and the look at the slot hangs: the title waits there",
            Start::Both,
            title_behind_a_hang(),
            Want::Nothing,
        ),
        (
            "a program saves a task late, takes it back and saves the page with the value of the last sync",
            Start::FileOnly,
            vec![
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::SetTask,
                    at: 0,
                    other: 0,
                },
                holon(HolonOp::Move, 4),
                Rest,
                Late { buffer: 2 },
                Undo { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
            ],
            Want::Nothing,
        ),
        (
            "a program deletes a line that Holon deletes and brings back before the core looks",
            Start::Both,
            vec![
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Delete,
                    at: 0,
                    other: 0,
                },
                holon(HolonOp::Delete, 3),
                holon(HolonOp::Edit, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                FolderGone,
                holon(HolonOp::BringBack, 2),
            ],
            Want::Nothing,
        ),
        (
            "a program deletes a line that Holon deletes, a write finds no folder, and Holon brings the line back",
            Start::Both,
            vec![
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Delete,
                    at: 0,
                    other: 0,
                },
                holon(HolonOp::Delete, 3),
                holon(HolonOp::Edit, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                FolderGone,
                ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                },
                holon(HolonOp::BringBack, 2),
            ],
            Want::Nothing,
        ),
        (
            "a program deletes a line that Holon deletes, the process ends, and Holon brings the line back",
            Start::Both,
            vec![
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Delete,
                    at: 0,
                    other: 0,
                },
                holon(HolonOp::Delete, 3),
                holon(HolonOp::Edit, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Stop,
                Crash { back: 0 },
                holon(HolonOp::BringBack, 2),
            ],
            Want::Nothing,
        ),
        (
            "a program pastes a line with its id, and the old text with the id two times takes a late save",
            Start::FileOnly,
            vec![
                Open { buffer: 1 },
                Open { buffer: 2 },
                Type {
                    buffer: 2,
                    op: TextOp::Paste,
                    at: 0,
                    other: 0,
                },
                FolderGone,
                holon(HolonOp::Edit, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Rest,
                Late { buffer: 1 },
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line and brings it back between the two halves of a save that typed over it",
            Start::Both,
            back_in_half(SaveHow::DeleteCreate),
            Want::Nothing,
        ),
        (
            "Holon deletes a line and brings it back while a save that typed over it has emptied the file",
            Start::Both,
            back_in_half(SaveHow::EmptyThenWrite),
            Want::Nothing,
        ),
        (
            "an old buffer saves over a new title, empties the file, another program puts an empty file at the path, and the old buffer saves again",
            Start::FileOnly,
            vec![
                OPEN,
                holon(HolonOp::Title, 0),
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                SAVE,
                Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Open { buffer: 2 },
                Save {
                    buffer: 2,
                    how: SaveHow::Rename,
                },
                SAVE,
            ],
            Want::Nothing,
        ),
        (
            "after a stop the second half of an old save writes the old title over a new one",
            Start::Both,
            old_title_after_a_stop(Fault::After),
            Want::Nothing,
        ),
    ]
}

/// Program 0 types over the last line and saves the first half; Holon deletes
/// the line and brings it back; the rest ends the save.
fn back_in_half(how: SaveHow) -> Vec<Action> {
    use Action::*;
    vec![
        OPEN,
        typed(TextOp::Edit, 2),
        Save { buffer: 0, how },
        holon(HolonOp::Delete, 2),
        holon(HolonOp::BringBack, 0),
        Rest,
    ]
}

/// Two programs save late into their slots; program 1 begins a save in two
/// halves, Holon sets a title, the write of Holon ends, its records are saved
/// with the end `records`, and a stop comes.
pub fn old_title_after_a_stop(records: Fault) -> Vec<Action> {
    use Action::*;

    use super::fault_cases::Extra as X;
    let typed = |buffer| Type {
        buffer,
        op: TextOp::Edit,
        at: 0,
        other: 0,
    };
    let damage = DamagePage {
        at: 1,
        lines_gone: false,
    };
    vec![
        OPEN,
        holon(HolonOp::Edit, 0),
        Settle,
        Open { buffer: 1 },
        holon(HolonOp::Edit, 0),
        Settle,
        Rest,
        damage.clone(),
        typed(0),
        Late { buffer: 0 },
        Extra(X::Pass { ms: 2000 }),
        typed(1),
        Late { buffer: 1 },
        Extra(X::Pass { ms: 0 }),
        typed(0),
        Late { buffer: 0 },
        Extra(X::SlotsWait { older: 0, newer: 1 }),
        damage,
        Save {
            buffer: 1,
            how: SaveHow::DeleteCreate,
        },
        holon(HolonOp::Title, 0),
        SAVE,
        ReleaseKind {
            kind: Kind::LookAtSlot,
            fault: Fault::Before,
        },
        Release {
            at: 0,
            fault: records,
        },
        Crash { back: 0 },
    ]
}

/// Two programs save late into their slots; the first one then saves a title
/// late, and the next look at its slot hangs until the rest.
fn title_behind_a_hang() -> Vec<Action> {
    use Action::*;

    use super::fault_cases::Extra as X;
    let typed_1 = Type {
        buffer: 1,
        op: TextOp::Edit,
        at: 1,
        other: 0,
    };
    let damage = DamagePage {
        at: 1,
        lines_gone: false,
    };
    vec![
        OPEN,
        holon(HolonOp::Edit, 0),
        Settle,
        Open { buffer: 1 },
        holon(HolonOp::Edit, 0),
        Settle,
        Rest,
        damage.clone(),
        typed(TextOp::Edit, 1),
        Late { buffer: 0 },
        Extra(X::Pass { ms: 2000 }),
        typed_1,
        Late { buffer: 1 },
        Extra(X::Pass { ms: 0 }),
        typed(TextOp::Edit, 1),
        Late { buffer: 0 },
        Extra(X::SlotsWait { older: 0, newer: 1 }),
        damage,
        RunUntil(Kind::Read),
        typed(TextOp::Title, 0),
        Late { buffer: 0 },
        Advance { ms: 1100 },
        ReleaseKind {
            kind: Kind::View,
            fault: Fault::Late,
        },
        Release {
            at: 0,
            fault: Fault::Hang,
        },
    ]
}

fn undone_bare_word(two: bool) -> Vec<Action> {
    use Action::*;

    use super::fault_cases::Extra as X;
    let mut steps = vec![AtOnce, OPEN, holon(HolonOp::Edit, 0), Settle];
    if two {
        steps.extend([Open { buffer: 1 }]);
    }
    steps.extend([
        holon(HolonOp::Edit, 0),
        Settle,
        Rest,
        DamagePage {
            at: 1,
            lines_gone: false,
        },
    ]);
    steps.extend([
        typed(TextOp::Edit, 2),
        Late { buffer: 0 },
        Extra(X::Pass { ms: 2000 }),
    ]);
    if two {
        let typed_1 = Type {
            buffer: 1,
            op: TextOp::Edit,
            at: 2,
            other: 0,
        };
        steps.extend([typed_1, Late { buffer: 1 }]);
    }
    steps.extend([
        Extra(X::Pass { ms: 0 }),
        typed(TextOp::Edit, 2),
        Late { buffer: 0 },
    ]);
    if two {
        steps.push(Extra(X::SlotsWait { older: 0, newer: 1 }));
    }
    steps.extend([
        DamagePage {
            at: 1,
            lines_gone: false,
        },
        Crash { back: 0 },
        Settle,
        Undo { buffer: 0 },
        SAVE,
        holon(HolonOp::SetShown, 0),
    ]);
    steps
}

fn late_word_on_its_own_line() -> Vec<Action> {
    use Action::*;
    let child = Type {
        buffer: 0,
        op: TextOp::AddChild,
        at: 1,
        other: 0,
    };
    let mut steps = two_late_words(2);
    steps.extend([
        child,
        Late { buffer: 0 },
        holon(HolonOp::Edit, 0),
        holon(HolonOp::SetShown, 0),
    ]);
    steps
}

/// Program 0 saves a word late into its slot; Holon takes it in and writes the
/// page; then program 0 saves another word there.
fn late_twice() -> Vec<Action> {
    use Action::*;
    vec![
        OPEN,
        holon(HolonOp::Edit, 0),
        Settle,
        typed(TextOp::Edit, 2),
        Late { buffer: 0 },
        Pass { ms: 3_000 },
        typed(TextOp::Edit, 2),
        Late { buffer: 0 },
    ]
}

/// The same, up to the moment when the job of the second word changes the
/// store.
fn late_in_the_window() -> Vec<Action> {
    use Action::*;
    let mut steps = late_twice();
    // The next look at the slot comes 300 s after its first save.
    steps.extend([Pass { ms: 298_500 }, RunUntil(Kind::Apply)]);
    steps
}

/// Program 0 deletes a line, and its save comes off into a slot.
fn late_deletion() -> Vec<Action> {
    use Action::*;
    vec![
        OPEN,
        typed(TextOp::Delete, 1),
        holon(HolonOp::Edit, 0),
        Settle,
        Late { buffer: 0 },
        Rest,
    ]
}

/// Programs 0 and 1 read the line `at`; both type over it and save late
/// into their slots, 0 two times; the page is damaged before and after.
fn two_late_words(at: usize) -> Vec<Action> {
    use Action::*;

    use super::fault_cases::Extra as X;
    let typed_1 = Type {
        buffer: 1,
        op: TextOp::Edit,
        at,
        other: 0,
    };
    vec![
        AtOnce,
        OPEN,
        holon(HolonOp::Edit, 0),
        Settle,
        Open { buffer: 1 },
        holon(HolonOp::Edit, 0),
        Settle,
        Rest,
        DamagePage {
            at: 1,
            lines_gone: false,
        },
        typed(TextOp::Edit, at),
        Late { buffer: 0 },
        Extra(X::Pass { ms: 2000 }),
        typed_1,
        Late { buffer: 1 },
        Extra(X::Pass { ms: 0 }),
        typed(TextOp::Edit, at),
        Late { buffer: 0 },
        Extra(X::SlotsWait { older: 0, newer: 1 }),
        DamagePage {
            at: 1,
            lines_gone: false,
        },
    ]
}

/// A program saves a typed word at the end of the page and a line that is no
/// outline, the person answers RewriteFromStore, and the program saves the same
/// text again before the answer acts: with `cut`, the disk loses the last
/// letter of it.
pub fn saved_again_after_answer(cut: bool) -> Vec<Action> {
    use Action::*;
    let mut steps = vec![
        OPEN,
        typed(TextOp::Edit, 2),
        typed(TextOp::Garble, 0),
        SAVE,
        Settle,
        Answer {
            at: 0,
            pick: 0,
            agent: false,
            old: false,
        },
    ];
    steps.extend(cut.then_some(CutSlots));
    steps.push(SAVE);
    steps
}

/// [`two_late_words`] at the third line without its first step, and program 1
/// waits `ms` after its late save.
fn late_words_after(ms: u64) -> Vec<Action> {
    use Action::Extra;

    use super::fault_cases::Extra as X;
    let wait = |step| match step {
        Extra(X::Pass { ms: 0 }) => Extra(X::Pass { ms }),
        step => step,
    };
    two_late_words(2).into_iter().skip(1).map(wait).collect()
}

/// A save of the page is cut and loses its last line; the program opens the
/// cut text, and `then` follows. `two`: a second program opens the whole page
/// before the cut. The org form opens no cut text.
fn cut_then(two: bool, then: Vec<Action>) -> Vec<Action> {
    use Action::*;
    let mut steps = vec![Extra(super::fault_cases::Extra::OnlyOutline)];
    steps.extend(fault_of(Kind::LookAtSlot, Fault::Before));
    steps.extend(two.then_some(Open { buffer: 2 }));
    steps.extend([
        CutSlots,
        OPEN,
        SAVE,
        CutSlots,
        OPEN,
        Late { buffer: 0 },
        OPEN,
    ]);
    steps.extend(then);
    steps
}

/// Program 0 opens the page before Holon writes w4 on line 1 (`late`: after
/// it) and types w5 over it; while the next write of Holon runs, a program
/// saves in place, the user deletes the file, and program 0 saves at the free
/// path. `other`: program 1, that read w4, makes the first save.
pub fn save_delete_save(other: bool, late: bool) -> Vec<Action> {
    use Action::*;
    let first = usize::from(other);
    let open = if late {
        vec![holon(HolonOp::Edit, 0), Settle, OPEN]
    } else {
        vec![OPEN, holon(HolonOp::Edit, 0), Settle]
    };
    let rest = vec![
        Open { buffer: 1 },
        typed(TextOp::Edit, 0),
        Type {
            buffer: 1,
            op: TextOp::Edit,
            at: 2,
            other: 0,
        },
        holon(HolonOp::Edit, 1),
        RunUntil(Kind::Change),
        Save {
            buffer: first,
            how: SaveHow::InPlace,
        },
        DeleteFile,
        SAVE,
        Rest,
    ];
    [open, rest].concat()
}

/// The last commits of the records are gone at a start.
pub fn older_records() -> Vec<(String, Start, Vec<Action>, Want)> {
    use Action::*;
    let mut cases = Vec::new();
    for commits in 1..=MOST_LOST {
        let lost = CrashOldRecords { commits };
        for (name, mut steps, want) in [
            (
                "nothing else changed after a take-in",
                vec![Rest, OPEN, typed(TextOp::Edit, 0), SAVE, Rest],
                Want::Nothing,
            ),
            (
                "nothing else changed after a write",
                vec![Rest, holon(HolonOp::Edit, 0), Rest],
                Want::Nothing,
            ),
            (
                "Holon deletes a line, and the file is written",
                vec![Rest, holon(HolonOp::Delete, 1), Rest],
                Want::Nothing,
            ),
            (
                "an outside edit deletes a line",
                vec![Rest, OPEN, typed(TextOp::Delete, 1), SAVE, Rest],
                Want::Nothing,
            ),
            ("nothing else changed", vec![Rest], Want::Nothing),
            (
                "Holon deletes the page, and it comes back",
                vec![
                    Rest,
                    DeletePage,
                    Rest,
                    PageBack,
                    super::fault_cases::release(Kind::Save),
                ],
                // The third record from the end has an open write, so the page
                // gets its file again.
                match commits {
                    2 => super::page_deleted::WENT_AT_START,
                    _ => Want::Nothing,
                },
            ),
            (
                "Holon deletes the page, it comes back, and its file is written",
                vec![Rest, DeletePage, Rest, PageBack, Rest],
                Want::Nothing,
            ),
            (
                "the file goes back to its older text",
                vec![
                    Rest,
                    OPEN,
                    typed(TextOp::Edit, 0),
                    SAVE,
                    Rest,
                    Undo { buffer: 0 },
                    SAVE,
                ],
                match commits {
                    // The mark of the take-in says whose word the store has.
                    1 | 2 => Want::Nothing,
                    _ => Want::Has("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
                },
            ),
            (
                "the file goes back to its older text, and Holon changes the line",
                vec![
                    Rest,
                    OPEN,
                    typed(TextOp::Edit, 0),
                    SAVE,
                    Rest,
                    Undo { buffer: 0 },
                    SAVE,
                    holon(HolonOp::Edit, 0),
                    super::fault_cases::release(Kind::Save),
                ],
                match commits {
                    1 => Want::Nothing,
                    _ => Want::Has("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
                },
            ),
            (
                "an outside edit after a take-in",
                vec![
                    Rest,
                    OPEN,
                    typed(TextOp::Edit, 0),
                    SAVE,
                    Rest,
                    typed(TextOp::Edit, 1),
                    SAVE,
                ],
                Want::Nothing,
            ),
            (
                "an outside edit after a write",
                vec![
                    Rest,
                    holon(HolonOp::Edit, 0),
                    Rest,
                    OPEN,
                    typed(TextOp::Edit, 0),
                    SAVE,
                ],
                Want::Nothing,
            ),
        ] {
            steps.extend([lost.clone(), Rest]);
            cases.push((
                format!("the records lose {commits} commits: {name}"),
                Start::Both,
                steps,
                want,
            ));
        }
        for start in [Start::FileOnly, Start::PageOnly] {
            for (name, steps) in [
                ("nothing else changed", vec![Rest]),
                (
                    "an outside edit",
                    vec![Rest, OPEN, typed(TextOp::Edit, 0), SAVE],
                ),
                (
                    "an edit in Holon and one outside",
                    vec![
                        Rest,
                        OPEN,
                        typed(TextOp::Edit, 0),
                        SAVE,
                        holon(HolonOp::Edit, 1),
                    ],
                ),
                ("the page is deleted", vec![Rest, DeletePage]),
            ] {
                // The first write of a page saves two commits.
                if start == Start::PageOnly && commits > 2 {
                    continue;
                }
                cases.push((
                    format!("the first record loses {commits} commits, {start:?}: {name}"),
                    start,
                    [steps, vec![lost.clone(), Rest]].concat(),
                    Want::Nothing,
                ));
            }
        }
    }
    cases
}

/// A look at a slot hangs, and an old window saves into a slot after it. An odd
/// call hangs until the process ends, an even one ends at the rest: `one_more`
/// call before gives the other of the two.
fn hung_look_then_late_save(read_failed: bool, one_more: bool) -> Vec<Action> {
    let listing = if one_more {
        vec![Action::WatchLost, Action::Settle]
    } else {
        vec![]
    };
    let (first, at) = if read_failed {
        let hang = Action::ReleaseKind {
            kind: Kind::LookAtSlot,
            fault: Fault::Hang,
        };
        let steps = [
            fault_of(Kind::ReadSlot, Fault::Before),
            vec![Action::Open { buffer: 2 }, hang],
        ];
        (steps.concat(), 2)
    } else {
        let open = vec![Action::Open { buffer: 2 }];
        ([open, fault_of(Kind::LookAtSlot, Fault::Hang)].concat(), 1)
    };
    let save = vec![
        Action::Type {
            buffer: 2,
            op: TextOp::Edit,
            at,
            other: 0,
        },
        Action::Late { buffer: 2 },
    ];
    [listing, first, save].concat()
}

fn is_second_name(n: &Notice) -> bool {
    matches!(n.what, What::Refused(Cause::SecondNameOfSlot { .. }))
}
