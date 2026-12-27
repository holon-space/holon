//! Rare faults that random runs found. Each test is red until its fault is
//! repaired; until then [`rare_fault`] counts it in the random cases.

use super::calls::Kind;
use super::case::Action;
use super::case::Odd;
use super::case::SaveHow;
use super::disk::Fault;
use super::drawn::deliver;
use super::drawn::end;
use super::drawn::holon;
use super::drawn::open;
use super::drawn::release;
use super::drawn::save;
use super::drawn::typed;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::places::To;
use super::property::Start;
use super::property::rare_fault;
use super::property::run_drawn;

fn check(start: Start, steps: &[Action]) {
    if let Err(red) = run_drawn(false, start, false, steps) {
        panic!("{:?}: {red}", rare_fault(&red));
    }
}

/// A line with a value is cut and pasted in the file, and a crash takes the
/// store back: the value is in no text and no notice names it.
#[test]
#[ignore = "known red: Keep your last state when Holon starts with older records after a crash"]
fn known_red_a_crash_loses_the_value_of_a_line_that_was_cut_and_pasted() {
    check(
        Start::FileOnly,
        &[
            Action::DeletePage,
            open(1),
            typed(1, TextOp::AddBlock(3), 3, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(
                1,
                TextOp::MoveBlock {
                    n: 3,
                    to: To::First,
                },
                0,
                3,
            ),
            save(1, SaveHow::InPlace),
            Action::Close { at: 0 },
            holon(HolonOp::Edit, 0, 0),
            Action::Finish { buffer: 2 },
            holon(HolonOp::Edit, 0, 0),
            Action::DeletePage,
            holon(HolonOp::Edit, 3, 3),
            Action::Advance { ms: 10 },
            save(1, SaveHow::EmptyThenWrite),
            Action::DamagePage {
                at: 3,
                lines_gone: true,
            },
            typed(1, TextOp::Edit, 7, 5),
            deliver(2, false),
            Action::Odd(Odd::PartUnreadable),
            open(0),
            typed(0, TextOp::CutBlock(2), 3, 0),
            save(0, SaveHow::InPlace),
            Action::Settle,
            typed(0, TextOp::InsertCut, 2, 0),
            save(0, SaveHow::InPlace),
            save(0, SaveHow::Rename),
            typed(1, TextOp::Unwrap, 1, 2),
            typed(2, TextOp::CutBlock(1), 6, 7),
            save(2, SaveHow::DeleteCreate),
            Action::Lose { at: 2 },
            typed(0, TextOp::ClearShown, 7, 2),
            save(0, SaveHow::EmptyThenWrite),
            holon(HolonOp::AddAfter, 1, 0),
            typed(0, TextOp::Middle, 6, 6),
            deliver(0, false),
            end(Kind::List, Fault::Hang),
            holon(HolonOp::SetPart, 1, 6),
            typed(2, TextOp::Append, 2, 7),
            deliver(3, false),
            open(1),
            typed(1, TextOp::AddBlock(3), 5, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(
                1,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                5,
            ),
            save(1, SaveHow::InPlace),
            open(1),
            typed(1, TextOp::CutBlock(2), 5, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            typed(1, TextOp::InsertCut, 1, 0),
            save(1, SaveHow::InPlace),
            Action::CrashOldRecords { commits: 3 },
        ],
    );
}

/// One window cuts and pastes a line, another one saves it at its old place,
/// and the page is deleted in Holon: the word stands two times without a
/// notice.
#[test]
#[ignore = "known red: Keep each text when copies of one line stand in several files"]
fn known_red_two_windows_and_a_deleted_page_leave_a_word_two_times() {
    check(
        Start::Both,
        &[
            open(0),
            typed(0, TextOp::AddBlock(3), 2, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            Action::WatchLost,
            holon(HolonOp::Edit, 2, 0),
            typed(0, TextOp::EditBold, 0, 0),
            save(1, SaveHow::InPlace),
            deliver(0, false),
            deliver(0, false),
            holon(HolonOp::SetTask, 0, 0),
            save(0, SaveHow::DeleteCreate),
            holon(
                HolonOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                6,
                0,
            ),
            holon(
                HolonOp::MoveBlock {
                    n: 1,
                    to: To::Under,
                },
                0,
                3,
            ),
            Action::DeleteFile,
            release(0, Fault::Hang),
            open(1),
            typed(1, TextOp::CutBlock(2), 4, 0),
            save(1, SaveHow::InPlace),
            Action::Rest,
            typed(1, TextOp::InsertCut, 0, 0),
            save(1, SaveHow::InPlace),
            typed(0, TextOp::Add, 0, 0),
            Action::RunUntil(Kind::Read),
            holon(HolonOp::MoveUnder, 1, 0),
            Action::DeletePage,
            Action::Finish { buffer: 1 },
            Action::Late { buffer: 0 },
            open(0),
            typed(0, TextOp::AddBlock(3), 1, 0),
            save(0, SaveHow::InPlace),
            Action::Settle,
            open(0),
            typed(
                0,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                1,
            ),
            save(0, SaveHow::InPlace),
            Action::Advance { ms: 1100 },
        ],
    );
}

/// A page is deleted, a crash takes the records back, and the next save brings
/// the page back without a notice.
#[test]
#[ignore = "known red: Keep your last state when Holon starts with older records after a crash"]
fn known_red_a_deleted_page_is_live_after_a_crash_with_old_records() {
    check(
        Start::Both,
        &[
            open(0),
            holon(HolonOp::Edit, 0, 0),
            Action::Rest,
            typed(0, TextOp::Garble, 0, 0),
            Action::Late { buffer: 0 },
            Action::Advance { ms: 600100 },
            end(Kind::Keep, Fault::Before),
            Action::Answer {
                at: 0,
                pick: 0,
                agent: false,
                old: false,
            },
            holon(HolonOp::Move, 0, 0),
            holon(HolonOp::AddBlock(2), 0, 0),
            Action::Answer {
                at: 0,
                pick: 0,
                agent: false,
                old: false,
            },
            holon(HolonOp::Move, 0, 0),
            deliver(0, false),
            end(Kind::ApplyDecided, Fault::Before),
            Action::Rest,
            Action::DamageRows(0),
            release(0, Fault::None),
            Action::Settle,
            release(0, Fault::None),
            Action::Crash { back: 0 },
            Action::RunUntil(Kind::Read),
            open(1),
            typed(1, TextOp::AddBlock(3), 4, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(1, TextOp::DeleteBlock(3), 1, 4),
            holon(HolonOp::MoveBlock { n: 3, to: To::Last }, 5, 6),
            save(1, SaveHow::InPlace),
            Action::Advance { ms: 600100 },
            Action::CloseCopy { at: 0 },
            release(0, Fault::None),
            holon(HolonOp::AddBlock(3), 5, 0),
            Action::WatchLost,
            typed(1, TextOp::CutBlock(1), 2, 1),
            Action::DeleteFile,
            end(Kind::Save, Fault::Late),
            deliver(0, false),
            Action::EndLate { at: 2 },
            Action::Rest,
            Action::CrashOldRecords { commits: 3 },
            deliver(0, false),
            Action::Undo { buffer: 0 },
            Action::Finish { buffer: 0 },
            end(Kind::ApplyDecided, Fault::Hang),
        ],
    );
}

/// Holon typed a new text over a synced word, and a window that was open since
/// before saves the old one again: the newer text stands, and nobody is told.
#[test]
#[ignore = "known red: Keep a copy when an older window saves over newer words"]
fn known_red_an_old_window_saves_an_older_word_over_a_newer_one_of_holon() {
    check(
        Start::Both,
        &[
            open(0),
            typed(0, TextOp::AddBlock(3), 0, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            release(0, Fault::None),
            holon(HolonOp::SetTask, 0, 0),
            Action::Crash { back: 0 },
            Action::DeleteFile,
            save(0, SaveHow::InPlace),
            Action::Advance { ms: 10 },
            Action::FolderGone,
            holon(HolonOp::Edit, 0, 0),
            open(1),
            typed(1, TextOp::AddBlock(3), 0, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(
                1,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                0,
            ),
            save(1, SaveHow::InPlace),
            deliver(0, false),
            holon(HolonOp::Title, 0, 0),
            deliver(0, false),
            holon(HolonOp::LongText, 0, 0),
            open(2),
            typed(2, TextOp::AddBlock(3), 1, 0),
            save(2, SaveHow::InPlace),
            Action::Settle,
            open(2),
            typed(2, TextOp::DeleteBlock(2), 0, 1),
            save(2, SaveHow::InPlace),
            typed(1, TextOp::SetShown, 1, 0),
            release(0, Fault::None),
            Action::DeleteFile,
            Action::EndLate { at: 0 },
            open(1),
            typed(1, TextOp::AddBlock(3), 0, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(
                1,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                0,
            ),
            save(1, SaveHow::InPlace),
        ],
    );
}

/// After a crash with old records Holon moves a line, and the page gets its old
/// order back: all texts stand, and nobody is told.
#[test]
#[ignore = "known red: Keep your last state when Holon starts with older records after a crash"]
fn known_red_a_move_in_holon_is_undone_after_a_crash_with_old_records() {
    check(
        Start::Both,
        &[
            open(0),
            typed(0, TextOp::AddBlock(3), 3, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            save(1, SaveHow::InPlace),
            deliver(0, false),
            Action::CrashOldRecords { commits: 3 },
            Action::RunUntil(Kind::Read),
            Action::DamageRows(0),
            Action::DeletePage,
            holon(HolonOp::Edit, 0, 0),
            Action::DeletePage,
            holon(HolonOp::Edit, 0, 0),
            Action::DamageRows(0),
            Action::Crash { back: 0 },
            deliver(0, false),
            Action::WatchLost,
            holon(HolonOp::Move, 2, 2),
            Action::FolderGone,
            Action::Lose { at: 0 },
            Action::Lose { at: 0 },
            deliver(0, false),
            Action::WatchLost,
        ],
    );
}

/// As above, and the old window also saves a line again that the person had
/// deleted in another program: it goes a second time, and nobody is told.
#[test]
#[ignore = "known red: Keep a copy when an older window saves over newer words"]
fn known_red_an_old_window_saves_an_older_word_and_a_line_that_another_program_deleted() {
    check(
        Start::Both,
        &[
            open(0),
            typed(0, TextOp::AddBlock(3), 0, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            release(0, Fault::None),
            holon(HolonOp::SetTask, 0, 0),
            Action::Crash { back: 0 },
            Action::DeleteFile,
            save(0, SaveHow::InPlace),
            Action::Advance { ms: 10 },
            Action::FolderGone,
            holon(HolonOp::Edit, 0, 0),
            open(1),
            typed(1, TextOp::AddBlock(3), 0, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(
                1,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                0,
            ),
            save(1, SaveHow::InPlace),
            deliver(0, false),
            holon(HolonOp::Title, 0, 0),
            deliver(0, false),
            holon(HolonOp::LongText, 0, 0),
            open(2),
            typed(2, TextOp::AddBlock(3), 1, 0),
            save(2, SaveHow::InPlace),
            Action::Settle,
            open(2),
            typed(2, TextOp::DeleteBlock(2), 0, 1),
            save(2, SaveHow::InPlace),
            Action::Undo { buffer: 1 },
            release(0, Fault::None),
            Action::DeleteFile,
            Action::EndLate { at: 0 },
            open(1),
            typed(1, TextOp::AddBlock(3), 0, 0),
            save(1, SaveHow::InPlace),
            Action::Settle,
            open(1),
            typed(
                1,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                0,
            ),
            save(1, SaveHow::InPlace),
        ],
    );
}

/// After the move Holon also types a new text: the text stands, and the page
/// has the order from before the move.
#[test]
#[ignore = "known red: Keep your last state when Holon starts with older records after a crash"]
fn known_red_a_move_and_a_later_edit_in_holon_after_a_crash_lose_the_new_order() {
    check(
        Start::Both,
        &[
            open(0),
            typed(0, TextOp::AddBlock(3), 3, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            save(1, SaveHow::InPlace),
            deliver(0, false),
            holon(HolonOp::Edit, 6, 0),
            deliver(0, false),
            Action::CrashOldRecords { commits: 3 },
            Action::RunUntil(Kind::Read),
            Action::DamageRows(0),
            Action::DeletePage,
            holon(HolonOp::Edit, 0, 0),
            Action::DeletePage,
            holon(HolonOp::Edit, 0, 0),
            Action::DamageRows(0),
            Action::Crash { back: 0 },
            deliver(0, false),
            holon(HolonOp::Edit, 18, 0),
            deliver(0, false),
            Action::WatchLost,
            holon(HolonOp::Move, 2, 2),
            Action::FolderGone,
            Action::Lose { at: 0 },
            deliver(0, false),
            end(Kind::Change, Fault::Before),
            holon(HolonOp::Edit, 0, 0),
            end(Kind::Change, Fault::Before),
        ],
    );
}

/// A move under another line, and the page goes and comes back before the
/// next write: the line stands at its old place again.
#[test]
#[ignore = "known red: Keep your last state when Holon starts with older records after a crash"]
fn known_red_a_move_under_a_line_and_a_return_of_the_page_after_a_crash_lose_the_new_place() {
    check(
        Start::Both,
        &[
            open(0),
            typed(0, TextOp::AddBlock(3), 3, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            save(1, SaveHow::InPlace),
            deliver(0, false),
            Action::CrashOldRecords { commits: 3 },
            Action::RunUntil(Kind::Read),
            Action::DamageRows(0),
            Action::DeletePage,
            holon(HolonOp::Edit, 0, 0),
            Action::DeletePage,
            holon(HolonOp::Edit, 0, 0),
            Action::DamageRows(0),
            Action::Crash { back: 0 },
            deliver(0, false),
            Action::WatchLost,
            holon(HolonOp::MoveUnder, 3, 0),
            Action::FolderGone,
            Action::PageBack,
            deliver(0, false),
            deliver(0, false),
            deliver(0, false),
        ],
    );
}
