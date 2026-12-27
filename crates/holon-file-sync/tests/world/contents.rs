//! Edits of what a line and a page hold: the fixed cases, and what the random
//! cases must reach.

use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;

use super::case::Action;
use super::case::Odd;
use super::case::SaveHow;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra;
use super::property::Start;
use super::property::Want;
use super::rest::PLAIN_KEPT;
use super::sides::HEAD_ALONE;
use super::sides::KEYWORD_ALONE;
use super::sides::KEYWORD_AND_TEXT;
use super::sides::KEYWORD_OF_BOTH;
use super::sides::TWO_KEYS;

/// Each comes up in some random case of a whole run.
pub const RANDOM: [&str; 18] = [
    "holon PageSecond",
    "type PageSecond",
    "holon PagePlain",
    HEAD_ALONE[2],
    TWO_KEYS,
    PLAIN_KEPT[0],
    PLAIN_KEPT[1],
    "holon PageShown",
    "type PageShown",
    "holon PageTop",
    "type PageTop",
    HEAD_ALONE[0],
    HEAD_ALONE[1],
    "org: Holon changes a keyword",
    "org: Type changes a keyword",
    KEYWORD_ALONE,
    KEYWORD_AND_TEXT,
    KEYWORD_OF_BOTH,
];

pub fn is_keyword(step: &Action) -> bool {
    matches!(
        step,
        Action::Holon {
            op: HolonOp::SetTask,
            ..
        } | Action::Type {
            op: TextOp::SetTask,
            ..
        }
    )
}

type Example = (&'static str, Start, Vec<Action>, Want);

const OPEN: Action = Action::Open { buffer: 0 };
const SAVE: Action = Action::Save {
    buffer: 0,
    how: SaveHow::InPlace,
};

fn holon(op: HolonOp, other: usize) -> Action {
    Action::Holon { op, at: 0, other }
}

fn typed(op: TextOp, other: usize) -> Action {
    Action::Type {
        buffer: 0,
        op,
        at: 0,
        other,
    }
}

/// The file and Holon change the first line, and neither knows of the other.
fn at_once(file: Action, in_holon: Action) -> Vec<Action> {
    vec![OPEN, file, in_holon, SAVE, Action::Rest]
}

pub fn cases() -> Vec<Example> {
    let copy = |n: &Notice| matches!(n.what, What::KeptCopy { .. });
    let three = |step: fn() -> Vec<Action>| (0..3).flat_map(|_| step()).collect::<Vec<_>>();
    vec![
        (
            "each side sets another key of the drawer of the page",
            Start::Both,
            [
                at_once(typed(TextOp::PageShown, 0), holon(HolonOp::PageSecond, 0)),
                at_once(typed(TextOp::PageSecond, 0), holon(HolonOp::PageShown, 0)),
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "Holon writes a plain property, state, priority and date on the page itself",
            Start::Both,
            [
                (0..4).map(|n| holon(HolonOp::PagePlain, n)).collect(),
                vec![Action::Rest],
                at_once(typed(TextOp::PageShown, 0), holon(HolonOp::PageShown, 0)),
                at_once(typed(TextOp::Title, 0), holon(HolonOp::Edit, 0)),
                vec![
                    Action::Crash { back: 0 },
                    Action::Rest,
                    OPEN,
                    typed(TextOp::Edit, 0),
                    SAVE,
                    Action::Rest,
                    holon(HolonOp::PagePlain, 8),
                    Action::Rest,
                ],
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a page with a plain property is deleted, and a program saves its file",
            Start::Both,
            vec![
                holon(HolonOp::PagePlain, 0),
                Action::Rest,
                OPEN,
                typed(TextOp::Title, 0),
                Action::DeletePage,
                SAVE,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon sets a property of the page, and the page is at rest",
            Start::Both,
            vec![holon(HolonOp::PageShown, 0), Action::Rest],
            Want::Nothing,
        ),
        (
            "a program sets a property of the page, another value, then takes it away",
            Start::Both,
            (0..3)
                .flat_map(|n| vec![OPEN, typed(TextOp::PageShown, n), SAVE, Action::Rest])
                .collect(),
            Want::Nothing,
        ),
        (
            "a program sets a property of the page, then Holon another value",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::PageShown, 0),
                SAVE,
                Action::Rest,
                holon(HolonOp::PageShown, 0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program sets the top text of the page, then Holon, then it goes",
            Start::Both,
            vec![
                Action::Extra(Extra::OnlyOrg),
                OPEN,
                typed(TextOp::PageTop, 0),
                SAVE,
                Action::Rest,
                holon(HolonOp::PageTop, 0),
                Action::Rest,
                holon(HolonOp::PageTop, 2),
                Action::Rest,
                holon(HolonOp::PageTop, 0),
                Action::Rest,
                OPEN,
                typed(TextOp::PageTop, 2),
                SAVE,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program changes the top text of the page, and Holon a line",
            Start::Both,
            [
                vec![Action::Extra(Extra::OnlyOrg)],
                at_once(typed(TextOp::PageTop, 0), holon(HolonOp::Edit, 0)),
            ]
            .concat(),
            Want::Nothing,
        ),
        (
            "a program changes a property of the page, and Holon a line",
            Start::Both,
            at_once(typed(TextOp::PageShown, 0), holon(HolonOp::Edit, 0)),
            Want::Nothing,
        ),
        (
            "a program sets a keyword, then the next one, then none",
            Start::Both,
            three(|| vec![OPEN, typed(TextOp::SetTask, 0), SAVE, Action::Rest]),
            Want::Nothing,
        ),
        (
            "Holon sets a keyword, then the next one, then none",
            Start::Both,
            three(|| vec![holon(HolonOp::SetTask, 0), Action::Rest]),
            Want::Nothing,
        ),
        (
            "a program changes the keyword of a line, and Holon its text",
            Start::Both,
            at_once(typed(TextOp::SetTask, 0), holon(HolonOp::Edit, 0)),
            Want::Nothing,
        ),
        (
            "a program changes the text of a line, and Holon its keyword",
            Start::Both,
            at_once(typed(TextOp::Edit, 0), holon(HolonOp::SetTask, 0)),
            Want::Nothing,
        ),
        (
            "a program and Holon set two keywords on one line",
            Start::Both,
            at_once(typed(TextOp::SetTask, 1), holon(HolonOp::SetTask, 0)),
            Want::Nothing,
        ),
        (
            // The merge of the world refuses such a long text.
            "a program types a long text, and Holon a word in the middle of it",
            Start::Both,
            vec![
                OPEN,
                typed(TextOp::LongText, 0),
                SAVE,
                Action::Rest,
                OPEN,
                typed(TextOp::Append, 0),
                holon(HolonOp::Middle, 0),
                SAVE,
                Action::Rest,
                holon(HolonOp::LongText, 0),
                Action::Rest,
                OPEN,
                typed(TextOp::Middle, 0),
                SAVE,
                Action::Rest,
            ],
            Want::Has("KeptCopy", copy),
        ),
        (
            "a late old text in a slot shows a deleted line under another one",
            Start::Both,
            vec![
                Action::Rest,
                Action::FolderGone,
                holon(HolonOp::Edit, 0),
                Action::Extra(Extra::Pass { ms: 20_000 }),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                Action::Odd(Odd::PartUnreadable),
                Action::Extra(Extra::Pass { ms: 0 }),
                Action::CutSlots,
                OPEN,
                holon(HolonOp::Delete, 0),
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Add,
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
                Action::Late { buffer: 0 },
                Action::DamageRows(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the folder changes while it is listed, and a program saves an edit",
            Start::Both,
            vec![
                Action::Rest,
                OPEN,
                typed(TextOp::Edit, 0),
                Action::Odd(Odd::NotStill),
                SAVE,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a value goes in the file, then another one in Holon",
            Start::Both,
            vec![
                holon(HolonOp::SetShown, 0),
                Action::Rest,
                OPEN,
                typed(TextOp::ClearShown, 0),
                SAVE,
                Action::Rest,
                holon(HolonOp::SetShown, 0),
                Action::Rest,
                holon(HolonOp::ClearShown, 0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "both sides give marks to a line, one after the other",
            Start::Both,
            (0..5)
                .flat_map(|other| {
                    vec![
                        OPEN,
                        typed(TextOp::EditBold, other),
                        SAVE,
                        Action::Rest,
                        holon(HolonOp::EditBold, other + 1),
                        Action::Rest,
                    ]
                })
                .collect(),
            Want::Nothing,
        ),
        (
            "Holon makes a word bold, and a program changes the text of the line",
            Start::Both,
            at_once(typed(TextOp::Edit, 0), holon(HolonOp::EditBold, 2)),
            Want::Has("KeptCopy", copy),
        ),
    ]
}
