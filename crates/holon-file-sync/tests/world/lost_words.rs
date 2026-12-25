//! Fixed cases of typed words that went without a notice.

use super::calls::Kind;
use super::case::Action;
use super::case::Odd;
use super::case::SaveHow;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra;
use super::fault_cases::open;
use super::fault_cases::save;
use super::fault_cases::typed;
use super::page_deleted::tells_copy;
use super::property::Start;
use super::property::Want;

fn holon(op: HolonOp) -> Action {
    Action::Holon {
        op,
        at: 0,
        other: 0,
    }
}

/// A person deletes the file while a write of Holon stands before its change of
/// the disk. `copy`: a kept copy that names the page lies beside it.
fn file_goes_under_a_write(copy: bool) -> Vec<Action> {
    let mut steps = Vec::new();
    if copy {
        steps.extend([
            holon(HolonOp::SetShown),
            open(0),
            Action::Type {
                buffer: 0,
                op: TextOp::Edit,
                at: 1,
                other: 0,
            },
            save(0),
            Action::Settle,
            Action::Crash { back: 2 },
            Action::Rest,
        ]);
    }
    steps.extend([
        holon(HolonOp::EditBold),
        Action::RunUntil(Kind::Change),
        Action::DeleteFile,
        Action::Settle,
        Action::Advance { ms: 5000 },
        Action::Settle,
        // Only an answer to the question about the file writes it again.
        Action::Answer {
            at: 0,
            pick: 1,
            agent: false,
            old: false,
        },
        Action::Rest,
    ]);
    steps
}

/// A late save goes into a kept copy, and the page and its file are both
/// deleted before a record has the deletion of the page.
/// `saved`: the first save of the kept copy ends good.
fn both_go_beside_a_kept_copy(op: TextOp, saved: bool) -> Vec<Action> {
    let fault = if saved { Fault::None } else { Fault::Before };
    vec![
        open(0),
        holon(HolonOp::Edit),
        Action::Rest,
        typed(0, op, 0),
        Action::Late { buffer: 0 },
        Action::Advance { ms: 600_100 },
        Action::ReleaseKind {
            kind: Kind::Keep,
            fault,
        },
        Action::DeletePage,
        Action::DeleteFile,
        Action::Crash { back: 0 },
        Action::Rest,
        Action::Extra(Extra::PageGone),
    ]
}

/// The same with two late saves, and the page comes back without a crash.
fn both_go_beside_two_late_saves() -> Vec<Action> {
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let late = |buffer| [typed(buffer, TextOp::Edit, 0), Action::Late { buffer }];
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let mut steps = Vec::new();
    for buffer in 0..2 {
        steps.extend([open(buffer), holon(HolonOp::Edit), Action::Settle]);
    }
    steps.extend([Action::Rest, damage()]);
    steps.extend(late(0));
    steps.push(pass(2000));
    steps.extend(late(1));
    steps.push(pass(0));
    steps.extend(late(0));
    steps.extend([
        Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
        damage(),
        Action::DeletePage,
        Action::DeleteFile,
        Action::PageBack,
        Action::Rest,
    ]);
    steps
}

/// A window types over a word that a take-in has just put into the store, and
/// the page goes and comes back in Holon before the record of that take-in.
fn replaced_before_the_page_comes_back() -> Vec<Action> {
    vec![
        Action::Open { buffer: 0 },
        Action::Type {
            buffer: 0,
            op: TextOp::AddBlock(3),
            at: 0,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Rest,
        Action::Open { buffer: 0 },
        Action::Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::ReleaseKind {
            kind: Kind::Read,
            fault: Fault::Hang,
        },
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 13,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Deliver {
            at: 0,
            double: false,
        },
        Action::Settle,
        Action::Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 19,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Deliver {
            at: 0,
            double: false,
        },
        Action::Release {
            at: 0,
            fault: Fault::None,
        },
        Action::Open { buffer: 0 },
        Action::Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::ReleaseKind {
            kind: Kind::Apply,
            fault: Fault::Late,
        },
        Action::EndLate { at: 0 },
        Action::Odd(Odd::SecondName),
        Action::Open { buffer: 2 },
        Action::Type {
            buffer: 2,
            op: TextOp::Edit,
            at: 31,
            other: 0,
        },
        Action::Save {
            buffer: 2,
            how: SaveHow::InPlace,
        },
        Action::Undo { buffer: 2 },
        Action::DeletePage,
        Action::PageBack,
        Action::DeletePage,
        Action::PageBack,
        Action::Rest,
    ]
}

/// Holon typed over a word, a window cuts the line and pastes it back, and an
/// older window saves the old word again.
fn old_window_over_a_pasted_line() -> Vec<Action> {
    vec![
        Action::Open { buffer: 0 },
        Action::Type {
            buffer: 0,
            op: TextOp::SetTask,
            at: 0,
            other: 0,
        },
        Action::Holon {
            op: HolonOp::SetTask,
            at: 0,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::Holon {
            op: HolonOp::Edit,
            at: 2,
            other: 1,
        },
        Action::CrashOldRecords { commits: 2 },
        Action::Release {
            at: 1,
            fault: Fault::After,
        },
        Action::Open { buffer: 0 },
        Action::Type {
            buffer: 0,
            op: TextOp::CutBlock(2),
            at: 7,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Type {
            buffer: 0,
            op: TextOp::InsertCut,
            at: 6,
            other: 0,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Open { buffer: 1 },
        Action::Holon {
            op: HolonOp::Append,
            at: 7,
            other: 2,
        },
        Action::Holon {
            op: HolonOp::CutLast,
            at: 7,
            other: 2,
        },
        Action::Release {
            at: 1,
            fault: Fault::None,
        },
        Action::RunUntil(Kind::Read),
        Action::FolderGone,
        Action::Save {
            buffer: 1,
            how: SaveHow::InPlace,
        },
        Action::Settle,
        Action::Rest,
        Action::Sleep { ms: 1000 },
        Action::Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Action::RunUntil(Kind::View),
        Action::Rest,
        Action::Open { buffer: 2 },
        Action::Type {
            buffer: 2,
            op: TextOp::CutBlock(1),
            at: 3,
            other: 0,
        },
        Action::Save {
            buffer: 2,
            how: SaveHow::InPlace,
        },
        Action::Rest,
        Action::Type {
            buffer: 2,
            op: TextOp::InsertCut,
            at: 0,
            other: 0,
        },
        Action::Save {
            buffer: 2,
            how: SaveHow::InPlace,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Action::Rest,
    ]
}

pub fn cases() -> Vec<(String, Start, Vec<Action>, Want)> {
    let copied = Want::Stays("a kept copy", tells_copy);
    let mut cases = vec![(
        "a page and its file go beside two late saves, and the page comes back".into(),
        Start::Both,
        both_go_beside_two_late_saves(),
        Want::Nothing,
    )];
    for (op, saved) in [(TextOp::Garble, false), (TextOp::Garble, true)] {
        cases.push((
            format!(
                "a page and its file go beside a kept copy: {op:?}, its first save good: {saved}"
            ),
            Start::Both,
            both_go_beside_a_kept_copy(op, saved),
            copied,
        ));
    }
    cases.push((
        "a window types over a word, and the page goes and comes back before the record has the word".into(),
        Start::Both,
        replaced_before_the_page_comes_back(),
        Want::Nothing,
    ));
    cases.push((
        "an old window saves the old word of a line that was cut and pasted back".into(),
        Start::Both,
        old_window_over_a_pasted_line(),
        Want::Nothing,
    ));
    cases.extend([false, true].map(|copy| {
        (
            format!("the file goes under a write of Holon, kept copy: {copy}"),
            Start::Both,
            file_goes_under_a_write(copy),
            Want::Nothing,
        )
    }));
    cases
}
