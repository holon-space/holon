//! Small cases that random runs found: an old window, a deleted file or a
//! page that comes back.

use holon_file_sync::decide::Asked;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;

use super::calls::Kind;
use super::came::TITLE_ONLY_IN_SLOT;
use super::case::Action;
use super::case::FILE;
use super::case::Odd;
use super::case::RETYPED;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::Extra;
use super::oracle::Why;
use super::oracle::copied_words;
use super::oracle::store_words;
use super::oracle::words_in;
use super::places::To;
use super::property::Start;
use super::property::Want;
use super::property::run_watched;
use super::records::MOST_LOST;

pub const STOP_ASKED: &str = "a stop beside the question about a page whose file a person deleted";
pub const STOP_NOT_ASKED_YET: &str =
    "a stop before the question about a page whose file a person deleted";

pub fn typed(buffer: usize, op: TextOp, at: usize, other: usize) -> Action {
    Action::Type {
        buffer,
        op,
        at,
        other,
    }
}

pub fn holon(op: HolonOp, at: usize, other: usize) -> Action {
    Action::Holon { op, at, other }
}

pub fn open(buffer: usize) -> Action {
    Action::Open { buffer }
}

pub fn save(buffer: usize, how: SaveHow) -> Action {
    Action::Save { buffer, how }
}

pub fn end(kind: Kind, fault: Fault) -> Action {
    Action::ReleaseKind { kind, fault }
}

pub fn release(at: usize, fault: Fault) -> Action {
    Action::Release { at, fault }
}

pub fn deliver(at: usize, double: bool) -> Action {
    Action::Deliver { at, double }
}

const LOST_ROW_WITH_THE_OLD_TITLE: &str = "the lost records had the row of a slot whose text has the title from before Holon gave a new one";
const LOST_ROW_BEHIND_A_MOVED_BLOCK: &str =
    "the lost records had the row of a slot, and a block with a new shown value moved";
const LOST_ROW_BESIDE_A_MOVE: &str =
    "the lost records had the row of a slot whose text the file still has, and its lines moved";

fn drawn() -> Vec<(&'static str, Start, Vec<Action>)> {
    vec![
        (
            LOST_ROW_WITH_THE_OLD_TITLE,
            Start::Both,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                typed(0, TextOp::Edit, 0, 0),
                holon(HolonOp::Edit, 0, 0),
                Action::DeletePage,
                Action::Settle,
                typed(0, TextOp::Edit, 11, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                Action::Stop,
                Action::CutSlots,
                typed(0, TextOp::Edit, 19, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                holon(HolonOp::Title, 0, 0),
                typed(0, TextOp::Edit, 24, 0),
                save(0, SaveHow::EmptyThenWrite),
                Action::Finish { buffer: 0 },
                Action::Settle,
                Action::CrashOldRecords { commits: 3 },
                holon(HolonOp::Edit, 0, 0),
            ],
        ),
        (
            LOST_ROW_BEHIND_A_MOVED_BLOCK,
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                holon(HolonOp::SetShown, 0, 0),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 3,
                        to: To::Behind,
                    },
                    6,
                    2,
                ),
                save(0, SaveHow::InPlace),
                Action::CrashOldRecords { commits: 3 },
                Action::RunUntil(Kind::Read),
            ],
        ),
        (
            LOST_ROW_BESIDE_A_MOVE,
            Start::FileOnly,
            vec![
                Action::DeletePage,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    0,
                ),
                save(0, SaveHow::InPlace),
                Action::CrashOldRecords { commits: 3 },
                Action::DeletePage,
            ],
        ),
        (
            "two slow calls take an answer over the time limit of its job",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0, 0),
                end(Kind::LookAtSlot, Fault::Before),
                Action::Open { buffer: 0 },
                typed(0, TextOp::Garble, 3, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Advance { ms: 5100 },
                Action::RunUntil(Kind::List),
                holon(HolonOp::Edit, 0, 0),
                Action::Advance { ms: 5100 },
            ],
        ),
        (
            "the folder is back before Holon gets the end of the read that did not find it",
            Start::FileOnly,
            vec![
                holon(HolonOp::SetShown, 0, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Follow, Fault::Before),
                Action::FolderGone,
                release(0, Fault::None),
            ],
        ),
        (
            "the records that name the file go back, and a program saves the page that the user deleted",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Read),
                Action::Extra(Extra::FileText { cut: false }),
                end(Kind::Read, Fault::None),
                Action::Extra(Extra::FileTextGoes),
                Action::Extra(Extra::Pass { ms: 0 }),
                Action::Rest,
                Action::WatchLost,
                holon(HolonOp::Edit, 0, 0),
                Action::DeletePage,
                Action::CrashOldRecords { commits: 2 },
                Action::DeletePage,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                Action::DeleteFile,
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "a save ends the question about a page whose file a person deleted, and then the page goes",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::WatchLost,
                holon(HolonOp::Edit, 0, 0),
                holon(HolonOp::Edit, 7, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Settle,
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                holon(HolonOp::Edit, 15, 0),
                typed(0, TextOp::Delete, 15, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Close { at: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::DeletePage,
                Action::Rest,
            ],
        ),
        (
            "an old window saves over a synced line, and the page that Holon deleted comes back",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Read),
                Action::Extra(Extra::FileText { cut: false }),
                end(Kind::Read, Fault::None),
                Action::Extra(Extra::Pass { ms: 1000 }),
                Action::Rest,
                Action::Open { buffer: 1 },
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 3, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::DeleteBlock(2), 2, 3),
                save(0, SaveHow::InPlace),
                Action::WatchLost,
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 7, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    6,
                    7,
                ),
                Action::Odd(Odd::PageOpen),
                typed(0, TextOp::Edit, 23, 0),
                save(0, SaveHow::InPlace),
                deliver(2, false),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "an old window saves a typed-over word back, and another program saves over it before a read",
            Start::FileOnly,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 7, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::Rest,
                holon(HolonOp::Delete, 7, 3),
                Action::Open { buffer: 2 },
                typed(2, TextOp::Edit, 9, 0),
                save(2, SaveHow::DeleteCreate),
                Action::Finish { buffer: 2 },
                holon(HolonOp::BringBack, 7, 3),
                Action::Undo { buffer: 2 },
                deliver(2, false),
                Action::Open { buffer: 0 },
                typed(0, TextOp::CutBlock(1), 4, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                typed(0, TextOp::InsertCut, 3, 0),
                save(0, SaveHow::InPlace),
                Action::Advance { ms: 5100 },
                Action::DeletePage,
                Action::Rest,
                typed(0, TextOp::Edit, 25, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                Action::Open { buffer: 0 },
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                end(Kind::ReadSlot, Fault::Hang),
                typed(0, TextOp::Middle, 0, 7),
                Action::Open { buffer: 1 },
                typed(1, TextOp::Edit, 40, 0),
                save(1, SaveHow::EmptyThenWrite),
                deliver(1, false),
                Action::Finish { buffer: 1 },
                Action::Lose { at: 1 },
                save(2, SaveHow::Rename),
                Action::FolderGone,
                Action::Stop,
                typed(0, TextOp::Edit, 49, 0),
                save(0, SaveHow::InPlace),
                Action::Lose { at: 3 },
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, after a crash and a failed removal of a slot",
            Start::FileOnly,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 3, 0),
                typed(0, TextOp::AddBlock(3), 5, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 5, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::MoveBlock { n: 2, to: To::Last }, 5, 5),
                holon(
                    HolonOp::MoveBlock {
                        n: 3,
                        to: To::Behind,
                    },
                    5,
                    2,
                ),
                save(1, SaveHow::InPlace),
                deliver(2, false),
                Action::Late { buffer: 1 },
                holon(HolonOp::EditBold, 5, 5),
                Action::RunUntil(Kind::Apply),
                typed(0, TextOp::Garble, 19, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 4,
                    agent: false,
                    old: false,
                },
                holon(HolonOp::AddAfter, 5, 1),
                Action::Open { buffer: 2 },
                Action::Crash { back: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                Action::Advance { ms: 600100 },
                Action::RunUntil(Kind::RemoveSlot),
                release(0, Fault::Before),
                Action::Rest,
                holon(HolonOp::Edit, 35, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "the file goes before a write, and an old window saves the text of the last sync",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::RunUntil(Kind::LookAtSlot),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "an old window saves a word as the last sync has it, and Holon typed over it",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Advance { ms: 600100 },
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                end(Kind::ReadSlot, Fault::Hang),
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 3, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    2,
                    3,
                ),
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 5, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::DeleteBlock(2), 4, 5),
                holon(HolonOp::DeleteBlock(2), 5, 0),
                save(2, SaveHow::InPlace),
                holon(HolonOp::AddAfter, 1, 0),
                holon(HolonOp::AddAfter, 2, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                typed(0, TextOp::Edit, 1, 0),
                typed(0, TextOp::Edit, 2, 0),
                typed(0, TextOp::Edit, 3, 0),
                save(0, SaveHow::InPlace),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 0, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 1, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 2, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::ApplyDecided),
                Action::DamagePage {
                    at: 1,
                    lines_gone: true,
                },
                holon(HolonOp::Edit, 0, 0),
                save(2, SaveHow::Rename),
                Action::Rest,
            ],
        ),
        (
            "a person deletes the file after damaged rows and a half save of a page without ids",
            Start::IdlessNoBase,
            vec![
                Action::Sleep { ms: 1000 },
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 3, 0),
                save(0, SaveHow::DeleteCreate),
                Action::Finish { buffer: 0 },
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::SetTask, 1, 1),
                save(2, SaveHow::InPlace),
                Action::DamageRows(2),
                Action::Sleep { ms: 3600000 },
                Action::Lose { at: 3 },
                typed(0, TextOp::Edit, 15, 0),
                save(0, SaveHow::InPlace),
                deliver(1, false),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(0, TextOp::Edit, 21, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::After),
                typed(0, TextOp::Edit, 26, 0),
                save(0, SaveHow::EmptyThenWrite),
                Action::Advance { ms: 600100 },
                Action::DeletePage,
                Action::DeleteFile,
                Action::Finish { buffer: 0 },
                Action::Rest,
            ],
        ),
        (
            "an old window saves a typed-over word back over a first write",
            Start::PageOnly,
            vec![
                Action::Open { buffer: 2 },
                typed(2, TextOp::SetShown, 7, 6),
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Apply, Fault::Before),
                Action::Rest,
                Action::Open { buffer: 1 },
                typed(1, TextOp::EditLast, 4, 7),
                save(2, SaveHow::InPlace),
                save(1, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "an old window saves over a synced line without an open write, and the page comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    3,
                    5,
                ),
                holon(HolonOp::Edit, 3, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                deliver(2, false),
                holon(HolonOp::LongText, 5, 0),
                holon(HolonOp::AddBlock(2), 1, 1),
                release(0, Fault::None),
                typed(0, TextOp::Edit, 11, 0),
                typed(2, TextOp::AddBlock(3), 7, 0),
                Action::Undo { buffer: 0 },
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    5,
                    7,
                ),
                typed(2, TextOp::Title, 4, 0),
                typed(0, TextOp::Edit, 21, 0),
                save(0, SaveHow::InPlace),
                Action::Lose { at: 1 },
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "the file of a synced word is deleted beside an older store, and its program saves again",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 7, 0),
                save(0, SaveHow::InPlace),
                deliver(3, false),
                holon(HolonOp::Edit, 11, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                Action::Crash { back: 2 },
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, after cut slots",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                end(Kind::ReadSlot, Fault::Late),
                holon(HolonOp::Edit, 9, 0),
                Action::EndLate { at: 2 },
                holon(HolonOp::Edit, 14, 0),
                deliver(2, false),
                save(0, SaveHow::InPlace),
                Action::FolderGone,
                release(2, Fault::Hang),
                release(0, Fault::None),
                deliver(1, false),
                Action::Odd(Odd::PageOpen),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 2, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::DeleteBlock(2), 5, 2),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::SetTask, 2, 7),
                holon(HolonOp::SetTask, 2, 4),
                save(1, SaveHow::InPlace),
                Action::CutSlots,
                holon(HolonOp::PagePlain, 3, 3),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::SetTask, 0, 2),
                holon(HolonOp::SetTask, 0, 7),
                save(2, SaveHow::InPlace),
                Action::Rest,
                holon(HolonOp::Middle, 6, 2),
                Action::CutSlots,
                holon(HolonOp::Delete, 4, 0),
                Action::Rest,
                holon(HolonOp::Edit, 49, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, and the page came back before",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::FreeSlot),
                end(Kind::FreeSlot, Fault::After),
                Action::Settle,
                Action::Open { buffer: 2 },
                save(2, SaveHow::InPlace),
                Action::Advance { ms: 1100 },
                Action::DeletePage,
                Action::PageBack,
                holon(HolonOp::Edit, 15, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                holon(HolonOp::PageShown, 0, 5),
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, after a lost watch",
            Start::PageOnly,
            vec![
                holon(HolonOp::EditLast, 2, 2),
                deliver(0, false),
                release(0, Fault::After),
                holon(HolonOp::Edit, 5, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                release(0, Fault::None),
                deliver(1, false),
                Action::WatchLost,
                Action::Settle,
                holon(HolonOp::SetTask, 2, 5),
                Action::Rest,
                holon(HolonOp::Edit, 22, 0),
                Action::Lose { at: 2 },
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "a program opens the file that another one emptied, and the page comes back after its save",
            Start::Both,
            vec![
                Action::Open { buffer: 2 },
                save(2, SaveHow::EmptyThenWrite),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 3, 0),
                Action::Settle,
                save(1, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a program that read the emptied page saves the empty text after the page and its file went",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                save(0, SaveHow::EmptyThenWrite),
                Action::Open { buffer: 1 },
                Action::Rest,
                Action::DeletePage,
                Action::Rest,
                save(1, SaveHow::InPlace),
            ],
        ),
        (
            "a stop beside the question about a deleted file, after damaged lines",
            Start::FileOnly,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 6, 0),
                typed(0, TextOp::Delete, 6, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Close { at: 0 },
                holon(HolonOp::Edit, 13, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::DamagePage {
                    at: 4,
                    lines_gone: true,
                },
                Action::Rest,
                holon(HolonOp::Edit, 20, 0),
                deliver(3, false),
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "a crash with an old store beside the question about a deleted file",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::Sleep { ms: 1000 },
                Action::Advance { ms: 1100 },
                holon(HolonOp::Edit, 0, 1),
                deliver(0, true),
                holon(HolonOp::Edit, 7, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                Action::Advance { ms: 600100 },
                Action::Crash { back: 3 },
                holon(HolonOp::Edit, 25, 0),
                Action::Settle,
                Action::Rest,
            ],
        ),
        (
            "a program types over a word in a slot, and the page comes back beside an open write",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                holon(HolonOp::Edit, 0, 0),
                holon(HolonOp::Title, 3, 7),
                holon(HolonOp::Middle, 4, 4),
                Action::Advance { ms: 10 },
                deliver(3, false),
                holon(HolonOp::SetPart, 0, 7),
                release(0, Fault::None),
                Action::Odd(Odd::SecondName),
                Action::Lose { at: 3 },
                end(Kind::Read, Fault::After),
                Action::DamagePage {
                    at: 6,
                    lines_gone: false,
                },
                Action::Lose { at: 1 },
                deliver(3, false),
                Action::Advance { ms: 5100 },
                holon(HolonOp::SetShown, 0, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Follow, Fault::Hang),
                Action::Open { buffer: 1 },
                holon(HolonOp::Edit, 7, 7),
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 4, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 5, 4),
                save(2, SaveHow::InPlace),
                Action::Undo { buffer: 2 },
                holon(HolonOp::SetShown, 1, 4),
                holon(HolonOp::ClearShown, 1, 4),
                deliver(0, false),
                release(3, Fault::None),
                end(Kind::Change, Fault::Late),
                Action::DamagePage {
                    at: 0,
                    lines_gone: true,
                },
                end(Kind::Save, Fault::Before),
                holon(HolonOp::Edit, 0, 0),
                Action::DamagePage {
                    at: 3,
                    lines_gone: true,
                },
                typed(1, TextOp::SetShown, 3, 3),
                holon(HolonOp::Edit, 5, 4),
                typed(0, TextOp::Edit, 2, 2),
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                save(0, SaveHow::InPlace),
                typed(0, TextOp::Edit, 63, 0),
                save(0, SaveHow::InPlace),
                deliver(3, false),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a program types over a line that has no id yet, and the page goes and comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(1), 3, 0),
                save(0, SaveHow::InPlace),
                Action::RunUntil(Kind::Change),
                Action::Open { buffer: 1 },
                typed(1, TextOp::Edit, 3, 0),
                save(1, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a window types over its own line that got an id since, and the page goes and comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                typed(0, TextOp::Edit, 3, 0),
                save(0, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a window types over the line before its own line that got an id since, and the page goes and comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                typed(0, TextOp::Edit, 2, 0),
                save(0, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a window types over its own line at the path of a deleted file, and the page goes and comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::WatchLost,
                holon(HolonOp::Delete, 5, 0),
                holon(HolonOp::Edit, 7, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Late { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                Action::Advance { ms: 600100 },
                typed(0, TextOp::Edit, 21, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                typed(0, TextOp::Edit, 27, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                typed(0, TextOp::Edit, 31, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "an old window empties the page and saves it, and the page comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 1 },
                typed(1, TextOp::Unwrap, 3, 5),
                Action::Open { buffer: 2 },
                typed(2, TextOp::Edit, 2, 0),
                save(2, SaveHow::EmptyThenWrite),
                Action::Rest,
                save(1, SaveHow::EmptyThenWrite),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 1, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "an old window saves over a synced line after two crashes, and the page comes back",
            Start::FileOnly,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 1, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                holon(HolonOp::Edit, 6, 2),
                Action::Crash { back: 0 },
                typed(0, TextOp::Edit, 5, 2),
                save(0, SaveHow::InPlace),
                holon(HolonOp::LongText, 7, 5),
                Action::Open { buffer: 1 },
                release(2, Fault::After),
                Action::CutSlots,
                typed(1, TextOp::PasteMore, 0, 3),
                deliver(3, true),
                release(3, Fault::Hang),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 3, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                holon(HolonOp::MoveBlock { n: 2, to: To::Last }, 0, 3),
                save(1, SaveHow::InPlace),
                Action::Rest,
                Action::Undo { buffer: 0 },
                Action::DamageRows(2),
                Action::Crash { back: 2 },
                Action::Stop,
                save(1, SaveHow::InPlace),
                Action::Rest,
                holon(HolonOp::SetUnseen, 0, 6),
                Action::DamagePage {
                    at: 7,
                    lines_gone: false,
                },
                Action::Crash { back: 0 },
                release(2, Fault::None),
                Action::Settle,
                holon(HolonOp::Edit, 36, 0),
                Action::Lose { at: 3 },
                Action::Rest,
                Action::Settle,
                typed(0, TextOp::Edit, 41, 0),
                save(0, SaveHow::InPlace),
                deliver(2, false),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a page without ids is deleted at once, then a stop",
            Start::IdlessNoBase,
            vec![
                Action::AtOnce,
                Action::DeletePage,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "an old window saves over new lines, and the page comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 5, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                save(0, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, after a cut and paste",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0, 0),
                end(Kind::View, Fault::After),
                Action::Open { buffer: 0 },
                typed(0, TextOp::CutBlock(2), 3, 0),
                save(0, SaveHow::InPlace),
                typed(0, TextOp::InsertCut, 1, 0),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 2 },
                typed(2, TextOp::Edit, 8, 0),
                deliver(3, false),
                Action::Undo { buffer: 2 },
                Action::Odd(Odd::NotStill),
                Action::Rest,
                holon(HolonOp::Edit, 15, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "an old window renames its text over new lines, and the page comes back",
            Start::Both,
            vec![
                Action::Open { buffer: 1 },
                typed(1, TextOp::Edit, 1, 0),
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 5, 0),
                Action::Undo { buffer: 1 },
                save(2, SaveHow::InPlace),
                Action::Settle,
                save(1, SaveHow::Rename),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, after many saves",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::SetTask, 1, 4),
                holon(HolonOp::SetTask, 1, 8),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 6, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::DeleteBlock(2), 6, 6),
                holon(
                    HolonOp::MoveBlock {
                        n: 3,
                        to: To::Behind,
                    },
                    4,
                    3,
                ),
                save(1, SaveHow::InPlace),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 1, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::MoveBlock { n: 3, to: To::Last }, 7, 1),
                holon(
                    HolonOp::MoveBlock {
                        n: 3,
                        to: To::First,
                    },
                    1,
                    4,
                ),
                save(1, SaveHow::InPlace),
                Action::Rest,
                Action::Undo { buffer: 0 },
                Action::Late { buffer: 0 },
                Action::Settle,
                Action::Rest,
                holon(HolonOp::EditBad, 2, 5),
                Action::Odd(Odd::NotStill),
                Action::Sleep { ms: 3600000 },
                Action::Rest,
                typed(0, TextOp::Garble, 32, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 3,
                    pick: 3,
                    agent: false,
                    old: true,
                },
                Action::Answer {
                    at: 1,
                    pick: 3,
                    agent: false,
                    old: false,
                },
                Action::DeletePage,
                release(3, Fault::Before),
                Action::PageBack,
                holon(HolonOp::Edit, 0, 3),
                save(0, SaveHow::Rename),
                holon(HolonOp::Edit, 2, 4),
                holon(HolonOp::Prepend, 2, 7),
                holon(HolonOp::SetHidden, 2, 4),
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                Action::Settle,
                Action::Settle,
                save(0, SaveHow::InPlace),
                Action::CutSlots,
                Action::Rest,
                holon(HolonOp::EditBad, 2, 5),
                holon(HolonOp::SetShown, 0, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                Action::Crash { back: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 1, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    2,
                    1,
                ),
                save(2, SaveHow::InPlace),
                save(0, SaveHow::InPlace),
                Action::Stop,
                Action::Stop,
                Action::DamagePage {
                    at: 4,
                    lines_gone: true,
                },
                release(2, Fault::After),
                typed(1, TextOp::PageShown, 6, 0),
                Action::Open { buffer: 0 },
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 5, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 2, 5),
                save(1, SaveHow::InPlace),
                deliver(0, false),
                Action::Rest,
                holon(HolonOp::Edit, 89, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "a stop beside the question about a deleted file, after a failed write",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 0, 0),
                end(Kind::Change, Fault::Before),
                Action::Open { buffer: 1 },
                typed(1, TextOp::CutBlock(2), 0, 1),
                holon(HolonOp::Edit, 5, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                holon(HolonOp::Edit, 10, 0),
                Action::Settle,
                Action::Stop,
                Action::Rest,
            ],
        ),
        (
            "an old window saves at the path of a deleted file that Holon also left free",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::SetTask, 0, 6),
                holon(HolonOp::SetTask, 0, 4),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(3, Fault::None),
                Action::Late { buffer: 0 },
                release(2, Fault::After),
                Action::Sleep { ms: 3600000 },
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 4, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddChild, 0, 0),
                save(2, SaveHow::InPlace),
                holon(HolonOp::Edit, 0, 0),
                end(Kind::Change, Fault::Late),
                Action::EndLate { at: 1 },
                typed(0, TextOp::Edit, 25, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::Maybe(&Action::DeleteFile),
                save(0, SaveHow::DeleteCreate),
                Action::Rest,
            ],
        ),
        (
            "two programs type into slots of a page that Holon deletes and brings back",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                Action::Open { buffer: 1 },
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                Action::Rest,
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Extra(Extra::Pass { ms: 2000 }),
                typed(1, TextOp::Edit, 1, 0),
                Action::Late { buffer: 1 },
                Action::Extra(Extra::Pass { ms: 1000 }),
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                holon(HolonOp::AddChild, 3, 0),
                holon(HolonOp::Delete, 1, 7),
                deliver(3, true),
                Action::Open { buffer: 2 },
                typed(2, TextOp::LongText, 7, 5),
                release(1, Fault::After),
                Action::Odd(Odd::NotStill),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 4, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::MoveBlock { n: 3, to: To::Last }, 0, 4),
                holon(HolonOp::DeleteBlock(3), 4, 6),
                save(1, SaveHow::InPlace),
                save(1, SaveHow::InPlace),
                Action::Odd(Odd::SecondName),
                typed(1, TextOp::SetTask, 6, 7),
                Action::Stop,
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 2, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    5,
                    2,
                ),
                save(2, SaveHow::InPlace),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    0,
                    2,
                ),
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 5, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 2,
                        to: To::Under,
                    },
                    2,
                    5,
                ),
                holon(HolonOp::AddChild, 0, 0),
                holon(HolonOp::AddChild, 0, 0),
                holon(HolonOp::AddChild, 0, 0),
                holon(HolonOp::MoveBlock { n: 3, to: To::Out }, 4, 3),
                save(2, SaveHow::InPlace),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 4, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(
                    1,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    6,
                    4,
                ),
                save(1, SaveHow::InPlace),
                Action::FolderGone,
                Action::Rest,
                Action::Undo { buffer: 1 },
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(3), 4, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::AddBlock(2), 2, 4),
                save(2, SaveHow::InPlace),
                Action::Rest,
                Action::Rest,
                save(2, SaveHow::InPlace),
                Action::Stop,
                typed(2, TextOp::Title, 0, 0),
                release(2, Fault::Hang),
                Action::Rest,
                typed(0, TextOp::PageShown, 7, 2),
                typed(0, TextOp::Edit, 87, 0),
                save(0, SaveHow::InPlace),
                Action::Lose { at: 3 },
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a program deletes three lines and then all, and the answer takes the text of the store",
            Start::NotesLost,
            vec![
                Action::AtOnce,
                holon(HolonOp::LongText, 0, 0),
                holon(HolonOp::Edit, 0, 0),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::DeleteBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 0 },
                typed(0, TextOp::CutBlock(2), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "a program cuts a line before the first take-in of a file whose base is damaged",
            Start::BaseNotKnown,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::CutBlock(1), 5, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "a program puts a line below another one that Holon moves to the end of its row",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    4,
                    0,
                ),
                holon(HolonOp::MoveBlock { n: 1, to: To::Last }, 4, 0),
                save(0, SaveHow::InPlace),
                Action::CutSlots,
            ],
        ),
        (
            "a program puts three lines below another one that Holon moves behind the first of them",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::View),
                end(Kind::View, Fault::Before),
                Action::Maybe(&Action::ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                }),
                Action::WatchLost,
                end(Kind::List, Fault::Before),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 3,
                        to: To::Under,
                    },
                    1,
                    0,
                ),
                holon(
                    HolonOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    4,
                ),
                save(0, SaveHow::InPlace),
            ],
        ),
        (
            "an old window changes the order of two lines and lacks a third one that Holon changed",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::WatchLost,
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 5, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                holon(HolonOp::LongText, 0, 0),
                Action::Open { buffer: 1 },
                typed(1, TextOp::Edit, 11, 0),
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 13, 0),
                typed(0, TextOp::Delete, 13, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Close { at: 0 },
                Action::Settle,
                Action::Undo { buffer: 1 },
                Action::Stop,
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    0,
                ),
                release(0, Fault::None),
                typed(0, TextOp::Edit, 25, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::WatchLost,
                Action::Maybe(&Action::RunUntil(Kind::ApplyDecided)),
                holon(HolonOp::AddAfter, 1, 0),
                holon(HolonOp::AddAfter, 2, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                typed(0, TextOp::Edit, 1, 0),
                typed(0, TextOp::Edit, 2, 0),
                typed(0, TextOp::Edit, 3, 0),
                save(0, SaveHow::InPlace),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 0, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 1, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 2, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::ApplyDecided),
                save(1, SaveHow::InPlace),
                holon(HolonOp::SetShown, 0, 0),
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Apply, Fault::Late),
                Action::EndLate { at: 0 },
            ],
        ),
        (
            "a text that was read before a late and a true answer stays out after a rewrite from Holon",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Read, Fault::Before),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 7, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                typed(0, TextOp::Garble, 12, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: true,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                holon(HolonOp::SetTask, 7, 0),
                save(0, SaveHow::InPlace),
                holon(HolonOp::AddBlock(2), 0, 0),
                holon(HolonOp::AddBlock(2), 0, 0),
                Action::Open { buffer: 2 },
                Action::DamageRows(0),
                holon(HolonOp::Edit, 2, 0),
                Action::DamageRows(0),
                save(2, SaveHow::DeleteCreate),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a text that was read before the answer stays out after a rewrite from Holon",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                typed(0, TextOp::Garble, 12, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Rest,
            ],
        ),
        (
            "a text that was read before the answer is in no refused text",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Open { buffer: 1 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                typed(1, TextOp::Garble, 12, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Rest,
            ],
        ),
        (
            "a text that was read before the answer about its cut text stays out",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                Action::CutSlots,
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Extra(Extra::CutAsked),
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Rest,
            ],
        ),
        (
            "a text that was read before the answer about an older cut text stays out",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Open { buffer: 1 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                Action::CutSlots,
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Extra(Extra::CutAsked),
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Rest,
            ],
        ),
        (
            "a text that is read after a rewrite from Holon comes in",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                typed(0, TextOp::Garble, 12, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
    ]
}

/// The user answers that the page stays: a word that only the last sync had is
/// in the file again or in a told copy.
fn the_answer_gives_the_last_sync_back() -> (String, Start, Vec<Action>, Want) {
    let cases = drawn();
    let (name, start, steps) = (cases.into_iter())
        .find(|(name, ..)| {
            *name == "a crash with an old store beside the question about a deleted file"
        })
        .unwrap();
    let answer = Action::Answer {
        at: 0,
        pick: 1,
        agent: false,
        old: false,
    };
    let steps = [steps, vec![answer, Action::Rest]].concat();
    (
        format!("{name}, and the page stays"),
        start,
        steps,
        Want::Nothing,
    )
}

/// Red until the answer keeps the word of the last sync: only the row of the
/// question has it, and the store is from before it.
#[test]
#[ignore = "known red: Keep the word of the last sync when you answer 'the page stays'"]
fn known_red_the_answer_that_a_page_stays_drops_a_word_that_an_old_store_lacks() {
    let (_, start, steps, want) = the_answer_gives_the_last_sync_back();
    let forms = [(false, false), (true, false), (false, true), (true, true)];
    let red = Vec::from_iter(forms.into_iter().filter_map(|(org, no_swap)| {
        let end = super::property::run_checked(org, start, no_swap, &steps, want, true);
        end.err()
            .map(|e| format!("org {org}, no_swap {no_swap}: {e}"))
    }));
    assert!(red.is_empty(), "{}", red.join("\n"));
}

/// The file of a page went with an edit of Holon that it lacked, and an old
/// window saves a text at its path that Holon refuses. The question stays, and
/// its answer writes over no text; when that text is gone, the answer acts.
fn a_refused_text_beside_the_question() -> Vec<(String, Start, Vec<Action>, Want)> {
    fn asked(n: &Notice) -> bool {
        (n.question.as_ref()).is_some_and(|q| matches!(q.asked, Asked::Page(_)))
    }
    let rewrite = Action::Answer {
        at: 0,
        pick: 1,
        agent: false,
        old: false,
    };
    let refused = vec![
        Action::Rest,
        Action::Open { buffer: 0 },
        holon(HolonOp::Edit, 0, 0),
        Action::RunUntil(Kind::Change),
        Action::DeleteFile,
        Action::Rest,
        typed(0, TextOp::Garble, 19, 0),
        save(0, SaveHow::InPlace),
        Action::Settle,
    ];
    let answered = [refused.clone(), vec![rewrite.clone(), Action::Settle]].concat();
    let gone = vec![Action::DeleteFile, Action::Rest, rewrite, Action::Rest];
    let then_gone = [refused.clone(), gone].concat();
    let both = Want::BeforeHelp("the refusal beside the question", |notices| {
        notices.iter().any(asked) && notices.iter().any(|n| matches!(n.what, What::Refused(_)))
    });
    [
        ("stands beside the question", refused, both),
        (
            "stands beside the question after its answer",
            answered,
            both,
        ),
        (
            "goes, and the answer acts",
            then_gone,
            Want::Ends("with the question", asked),
        ),
    ]
    .map(|(what, steps, want)| {
        let name = format!("a refused text at the path of a page without a file {what}");
        (name, Start::Both, steps, want)
    })
    .into()
}

/// The moment at which a line goes from the file and Holon gets its word.
#[derive(Debug, Clone, Copy)]
enum GivenAt {
    /// The take-in read the file and waits for the store.
    View,
    /// The take-in found a newer store three times and decides under its lock.
    Lock,
    /// The take-in read the line in a slot; the file has another text.
    Slot,
}

/// A program brings the first word of a line back, and a job reads it. Then the
/// line goes from the file, and the user gives Holon the same word.
fn a_word_goes_from_the_file_to_holon(at: GivenAt) -> (String, Start, Vec<Action>, Want) {
    let line = 2;
    let mut steps = vec![
        Action::Rest,
        Action::Open { buffer: 0 },
        typed(0, TextOp::Edit, line, 0),
        save(0, SaveHow::InPlace),
        Action::Rest,
        Action::Undo { buffer: 0 },
    ];
    // Only a line that both sides change makes the store newer for the take-in.
    // Both delete these: a kept copy would hold the word.
    let both_delete = [5, 4, 3];
    if matches!(at, GivenAt::Lock) {
        let added = both_delete.map(|_| holon(HolonOp::AddAfter, line, 0));
        steps.splice(1..1, added.into_iter().chain([Action::Rest]));
        steps.extend(both_delete.map(|other| typed(0, TextOp::Delete, other, 0)));
    }
    let first_word = save(0, SaveHow::InPlace);
    let mut program = 0;
    let held = match at {
        GivenAt::View => {
            steps.extend([first_word, Action::RunUntil(Kind::View)]);
            Kind::View
        }
        GivenAt::Lock => {
            steps.push(first_word);
            for other in both_delete {
                steps.extend([
                    Action::RunUntil(Kind::Apply),
                    holon(HolonOp::Delete, other, 0),
                    end(Kind::Apply, Fault::None),
                ]);
            }
            steps.push(Action::RunUntil(Kind::ApplyDecided));
            Kind::ApplyDecided
        }
        GivenAt::Slot => {
            program = 1;
            steps.extend([
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                first_word,
                end(Kind::Change, Fault::None),
                end(Kind::ReadSlot, Fault::None),
                Action::RunUntil(Kind::View),
                Action::Open { buffer: 1 },
            ]);
            Kind::View
        }
    };
    steps.extend([
        typed(program, TextOp::Delete, line, 0),
        save(program, SaveHow::InPlace),
        holon(HolonOp::FirstText, line, 0),
        end(held, Fault::None),
        Action::Rest,
    ]);
    let name = format!("a word goes from the file to Holon during a job, {at:?}");
    (name, Start::Both, steps, Want::Nothing)
}

/// The person replaces the word of a line in Holon, takes the line out of the
/// file and types the word again in Holon. `sync`: a rest after this step.
fn a_word_is_typed_again(sync: Option<usize>) -> Vec<Action> {
    let line = 2;
    let steps = [
        vec![holon(HolonOp::Edit, line, 0)],
        vec![
            Action::Open { buffer: 0 },
            typed(0, TextOp::Delete, line, 0),
            save(0, SaveHow::InPlace),
        ],
        vec![holon(HolonOp::FirstText, line, 0)],
    ];
    let mut all = vec![Action::Rest];
    for (at, step) in steps.into_iter().enumerate() {
        all.extend(step);
        all.extend((sync == Some(at)).then_some(Action::Rest));
    }
    all.push(Action::Rest);
    all
}

/// Known limit (RETYPED1987): the page equals the last sync, so the deletion in
/// the file wins without a notice. With a sync in between, or with the line in
/// the file, the word stands, and its loss is red.
#[test]
fn a_word_that_is_typed_again_as_synced_goes_with_its_line_in_the_file() {
    let in_file = vec![
        Action::Rest,
        holon(HolonOp::Edit, 2, 0),
        holon(HolonOp::FirstText, 2, 0),
        Action::Rest,
    ];
    let mut put_back = a_word_is_typed_again(None);
    let rest = put_back.pop();
    put_back.extend([Action::Undo { buffer: 0 }, save(0, SaveHow::InPlace)]);
    put_back.extend(rest);
    for (name, steps, met, stay) in [
        ("no sync", a_word_is_typed_again(None), 1, false),
        ("sync 0", a_word_is_typed_again(Some(0)), 0, true),
        ("sync 1", a_word_is_typed_again(Some(1)), 0, true),
        ("the file has the line", in_file, 0, true),
        ("the person puts the line back", put_back, 1, true),
    ] {
        for org in [false, true] {
            let case = format!("org {org}, {name}");
            let mut last = None;
            run_watched(org, Start::Both, &steps, &mut |case| {
                let world = &case.world;
                let stands = [
                    store_words(&world.store, &page_id()).contains("w3"),
                    words_in(world.disk.text(FILE).expect("a file")).contains("w3"),
                ];
                let limit = world.counts.get(RETYPED);
                last = Some((stands, limit, case.notices_at_rest.len()));
            })
            .unwrap_or_else(|red| panic!("{case}: {red}"));
            let (stands, limit, notices) = last.expect("steps");
            assert_eq!(stands, [stay; 2], "{case}");
            assert_eq!(limit, met, "{case}");
            if !stay {
                assert_eq!(notices, 0, "{case}");
                continue;
            }
            let lost = [Action::Extra(Extra::TextLost { at: 2 }), Action::Rest];
            let steps = [steps.clone(), lost.to_vec()].concat();
            let red = run_watched(org, Start::Both, &steps, &mut |_| {});
            let red = red.map(|_| ()).expect_err(&case);
            assert!(red.contains("O1: w3 (Holon) is lost"), "{case}: {red}");
        }
    }
}

/// The rules of the world permit both ends here: a person typed the word that
/// was read over the word of Holon. The answer decides for the word of Holon.
/// `replaced`: a program saved a later text without the word before the answer.
/// No look has read the end of a cut text, so a cut text replaces none.
// Example, not a PBT: the rows are the drawn case and its smallest forms.
#[test]
fn a_text_that_was_read_before_an_answer_stays_out_of_the_page() {
    for (name, read, replaced) in [
        (
            "a text that was read before a late and a true answer stays out after a rewrite from Holon",
            "w5",
            None,
        ),
        (
            "a text that was read before the answer stays out after a rewrite from Holon",
            "w4",
            None,
        ),
        (
            "a text that was read before the answer is in no refused text",
            "w4",
            Some(Why::OtherEditor),
        ),
        (
            "a text that was read before the answer about its cut text stays out",
            "w4",
            None,
        ),
        (
            "a text that was read before the answer about an older cut text stays out",
            "w4",
            None,
        ),
    ] {
        let (_, start, steps) = drawn().into_iter().find(|(n, ..)| *n == name).unwrap();
        for org in [false, true] {
            let case = format!("org {org}, {name}");
            let (mut waited, mut last) = (false, None);
            run_watched(org, start, &steps, &mut |case| {
                let world = &case.world;
                let store = store_words(&world.store, &page_id());
                let notices = world.core.as_ref().map(|core| core.notices());
                let asks = (notices.iter().flatten()).any(|n| n.question.is_some());
                waited |= asks && world.all_reads.contains(read) && !store.contains(read);
                let file = world.disk.text(FILE).map(words_in).unwrap_or_default();
                let told = copied_words(&world.disk, &case.notices_at_rest, &case.told_copies);
                last = Some((store, file, told, case.ledger.words.get(read).cloned()));
            })
            .unwrap_or_else(|red| panic!("{case}: {red}"));
            assert!(
                waited,
                "{case}: no question stood beside the text that was read"
            );
            let (store, file, told, word) = last.expect("steps");
            let word = word.expect("the word was typed");
            for (side, words) in [("store", store), ("file", file)] {
                assert!(
                    words.contains("w2") && !words.contains(read),
                    "{case}: {read} comes in after the answer, {side} {words:?}"
                );
            }
            match replaced {
                None => assert!(
                    told.contains(read),
                    "{case}: {read} is in no told copy, {told:?}, {word:?}"
                ),
                Some(_) => assert_eq!(
                    (word.excused, told.contains(read)),
                    (replaced, false),
                    "{case}: {word:?}"
                ),
            }
        }
    }
}

/// The records are older than the file and the store, which have the same new
/// title: only the job that finds this reads the file once more.
#[test]
fn a_title_that_both_sides_have_is_read_again_by_one_job_only() {
    for org in [false, true] {
        let reads = |start_again| {
            let steps = [
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Title, 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                start_again,
                Action::Rest,
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                Action::Crash { back: 0 },
                Action::Rest,
            ];
            let mut seen = Vec::new();
            run_watched(org, Start::Both, &steps, &mut |case| {
                seen.push(case.world.counts.get("Read None"));
            })
            .expect("the rules hold");
            [(4, 6), (6, 8), (8, 10)].map(|(from, to)| seen[to] - seen[from])
        };
        let known = reads(Action::Crash { back: 0 });
        let older = [1, 2, MOST_LOST].map(|commits| reads(Action::CrashOldRecords { commits }));
        // The last commits hold the new title already.
        assert!(
            older.iter().any(|older| older[0] > known[0]),
            "org {org}: {older:?}, {known:?}"
        );
        for older in older {
            assert_eq!(older[1..], known[1..], "org {org}");
        }
    }
}

/// The lost records had the row of a slot. Only a text with a word or a title
/// that the file lacks is told, and it stays told; without the loss nothing is.
#[test]
fn a_slot_without_its_row_is_told_only_for_a_word_that_its_file_lacks() {
    let older = Action::CrashOldRecords { commits: 3 };
    let late_word = |stop: Action| {
        vec![
            Action::Rest,
            Action::Open { buffer: 0 },
            holon(HolonOp::Edit, 0, 0),
            Action::Rest,
            typed(0, TextOp::Edit, 1, 0),
            Action::Late { buffer: 0 },
            stop,
            Action::Rest,
        ]
    };
    let mut cases = vec![
        ("a late word", Start::Both, late_word(older), true, true),
        (
            "a late word, all records",
            Start::Both,
            late_word(Action::Crash { back: 0 }),
            false,
            false,
        ),
    ];
    for (name, start, steps) in drawn() {
        if [LOST_ROW_WITH_THE_OLD_TITLE, LOST_ROW_BESIDE_A_MOVE].contains(&name) {
            let old_title = name == LOST_ROW_WITH_THE_OLD_TITLE;
            cases.push((name, start, steps, true, old_title));
        }
    }
    assert_eq!(cases.len(), 4);
    for (name, start, steps, row_gone, told) in cases {
        for org in [false, true] {
            let case = format!("org {org}, {name}");
            let mut last = None;
            run_watched(org, start, &steps, &mut |case| {
                let of_slot = |n: &&Notice| {
                    n.about == About::Vault && matches!(n.what, What::TextWaitsInSlot(_))
                };
                last = Some((
                    !case.world.records.rows_gone.is_empty(),
                    case.notices_at_rest.iter().filter(of_slot).count(),
                    case.world.counts.get(TITLE_ONLY_IN_SLOT) > 0,
                ));
            })
            .unwrap_or_else(|red| panic!("{case}: {red}"));
            let (gone, notices, by_title) = last.expect("steps");
            assert_eq!(gone, row_gone, "{case}: a slot without its row");
            assert_eq!(notices, usize::from(told), "{case}");
            assert_eq!(
                by_title,
                name == LOST_ROW_WITH_THE_OLD_TITLE,
                "{case}: another title"
            );
        }
    }
}

/// A window pastes a copy of a line and types over it. Its text goes into the
/// slot of the file and into the file, in both orders: one line, not two.
#[test]
fn a_copy_that_a_window_saves_in_a_slot_and_in_the_file_is_one_line() {
    let open = |buffer| Action::Open { buffer };
    let write = |buffer| save(buffer, SaveHow::InPlace);
    let add = |steps: &mut Vec<Action>| {
        steps.extend([open(0), typed(0, TextOp::AddBlock(3), 0, 0), write(0)]);
    };
    for (page_goes, slot_first) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut steps = Vec::new();
        add(&mut steps);
        steps.extend([Action::Rest, open(2), typed(2, TextOp::Paste, 0, 1)]);
        steps.extend(page_goes.then_some(Action::DeletePage));
        add(&mut steps);
        steps.extend([
            Action::Settle,
            open(0),
            typed(
                0,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                0,
            ),
            write(0),
            Action::Late { buffer: 2 },
        ]);
        steps.extend(slot_first.then_some(Action::Rest));
        steps.push(write(2));
        add(&mut steps);
        steps.extend([Action::Settle, open(0)]);
        steps.extend([
            typed(
                0,
                TextOp::MoveBlock {
                    n: 1,
                    to: To::Behind,
                },
                0,
                0,
            ),
            write(0),
        ]);
        steps.push(Action::Rest);
        run_watched(false, Start::Both, &steps, &mut |_| {})
            .unwrap_or_else(|red| panic!("page goes {page_goes}, slot first {slot_first}: {red}"));
    }
}

/// The opposite: a line that the person pastes two times stands two times more,
/// without a notice.
// Not drawn: the one form of this act.
#[test]
fn a_line_that_a_person_pastes_two_times_stands_three_times() {
    let twice = [
        Action::Open { buffer: 0 },
        typed(0, TextOp::CopyBlock(1), 1, 0),
        typed(0, TextOp::InsertCut, 1, 0),
        typed(0, TextOp::CopyBlock(1), 1, 0),
        typed(0, TextOp::InsertCut, 1, 0),
        save(0, SaveHow::InPlace),
        Action::Rest,
    ];
    let mut last = None;
    run_watched(false, Start::Both, &twice, &mut |case| {
        let text = case.world.disk.text(FILE).expect("the page has a file");
        last = Some((text.matches("- w2 ").count(), case.notices_at_rest.len()));
    })
    .unwrap_or_else(|red| panic!("pasted two times: {red}"));
    assert_eq!(last, Some((3, 0)), "lines with this text, notices");
}

/// Cases without an end or with a notice that seemed to have no cause.
#[test]
fn a_text_that_waits_comes_to_its_end_and_its_notice_has_a_cause() {
    for (name, org, start, steps) in waits() {
        run_watched(org, start, &steps, &mut |_| {})
            .unwrap_or_else(|red| panic!("org {org}, {name}: {red}"));
    }
}

/// The judge took each of these ends for a fault of Holon. With the count of
/// the rule that lets it pass.
#[test]
fn a_person_deletes_or_closes_what_a_true_notice_told() {
    let ends = [
        // A removal ends, the page lives again, and its file goes again.
        (
            None,
            Start::PageOnly,
            vec![
                release(0, Fault::None),
                release(0, Fault::Late),
                deliver(0, false),
                Action::EndLate { at: 0 },
                Action::DeleteFile,
                end(Kind::Change, Fault::Before),
                release(0, Fault::None),
            ],
        ),
        (
            Some(super::rest::TOLD_THEN_DELETED),
            Start::FileOnly,
            vec![
                open(0),
                typed(0, TextOp::CutBlock(2), 0, 0),
                save(0, SaveHow::InPlace),
                typed(0, TextOp::InsertCut, 0, 0),
                save(0, SaveHow::InPlace),
                open(0),
                save(0, SaveHow::InPlace),
                save(0, SaveHow::InPlace),
                holon(HolonOp::Edit, 0, 0),
                Action::Close { at: 0 },
                open(0),
                Action::Settle,
                Action::Close { at: 0 },
                Action::Crash { back: 0 },
                holon(HolonOp::Delete, 0, 0),
            ],
        ),
    ];
    for (rule, start, steps) in ends {
        super::property::run_drawn(false, start, false, &steps)
            .unwrap_or_else(|red| panic!("{rule:?}: {red}"));
        if let Some(rule) = rule {
            assert!(super::property::last_count(rule) > 0, "{rule}");
        }
    }
}

/// Red until a notice says that the texts differ only when they do.
#[test]
#[ignore = "known red: Make each notice true"]
fn known_red_a_copy_with_the_text_of_the_page_is_told_as_another_text() {
    let answer = || Action::Answer {
        at: 0,
        pick: 0,
        agent: false,
        old: false,
    };
    let steps = [
        release(0, Fault::None),
        Action::Close { at: 0 },
        Action::Settle,
        Action::Settle,
        Action::Crash { back: 0 },
        open(0),
        answer(),
        answer(),
        end(Kind::ApplyDecided, Fault::Before),
        Action::CloseCopy { at: 0 },
        Action::Odd(Odd::SecondName),
        holon(HolonOp::SetTask, 0, 0),
        Action::DeleteFile,
        Action::Rest,
    ];
    super::property::run_drawn(false, Start::Both, false, &steps)
        .unwrap_or_else(|red| panic!("{red}"));
}

/// A word that seemed to be lost, each with the count of its reason.
#[test]
fn a_word_that_seems_lost_is_away_by_a_counted_reason() {
    let mut wrong = vec![];
    for (reason, org, no_swap, start, steps) in seems_lost() {
        let end = super::property::run_checked(org, start, no_swap, &steps, Want::Nothing, true);
        if let Err(red) = end {
            wrong.push(format!("org {org}, {reason}: {red}"));
            continue;
        }
        let counted = [reason.to_string(), format!("O1 excused: {reason}")];
        let count: u64 = counted.iter().map(|c| super::property::last_count(c)).sum();
        if count == 0 {
            wrong.push(format!("org {org}, not counted: {reason}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[rustfmt::skip]
fn seems_lost() -> Vec<(&'static str, bool, bool, Start, Vec<Action>)> {
    vec![
        (
            super::oracle::BACK_AFTER_OLD_WINDOW,
            false,
            false,
            Start::Both,
            vec![
                Action::Rest,
                open(0),
                holon(HolonOp::Title, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 0, 0),
                save(0, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
            ],
        ),
        (
            super::oracle::PUT_BACK_ELSEWHERE,
            false,
            false,
            Start::Idless,
            vec![
                open(0),
                Action::Type { buffer: 0, op: TextOp::AddBlock(3), at: 1, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Settle,
                open(0),
                Action::Type { buffer: 0, op: TextOp::MoveBlock { n: 1, to: To::Under }, at: 4, other: 1 },
                Action::Holon { op: HolonOp::MoveBlock { n: 1, to: To::Last }, at: 1, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::WatchLost,
                Action::Deliver { at: 0, double: false },
                Action::Release { at: 0, fault: Fault::None },
                Action::ReleaseKind { kind: Kind::Read, fault: Fault::Never },
                Action::Holon { op: HolonOp::Edit, at: 4, other: 4 },
                Action::Holon { op: HolonOp::Move, at: 5, other: 3 },
                Action::Deliver { at: 3, double: true },
                Action::DamageRows(1),
                open(0),
                Action::Holon { op: HolonOp::Edit, at: 0, other: 0 },
                Action::Rest,
                Action::Type { buffer: 0, op: TextOp::Edit, at: 1, other: 0 },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::ReleaseKind { kind: Kind::ReadSlot, fault: Fault::Before },
                Action::Release { at: 2, fault: Fault::Never },
                Action::Holon { op: HolonOp::Edit, at: 0, other: 0 },
                Action::ReleaseKind { kind: Kind::SaveRecords, fault: Fault::Late },
                Action::EndLate { at: 1 },
                open(2),
                Action::Type { buffer: 2, op: TextOp::CutBlock(2), at: 6, other: 0 },
                Action::Save { buffer: 2, how: SaveHow::InPlace },
                Action::Type { buffer: 2, op: TextOp::InsertCut, at: 2, other: 0 },
                Action::Save { buffer: 2, how: SaveHow::InPlace },
                Action::Holon { op: HolonOp::SetTask, at: 2, other: 5 },
                Action::FolderGone,
                open(0),
                Action::Holon { op: HolonOp::Edit, at: 38, other: 0 },
                Action::Type { buffer: 0, op: TextOp::Delete, at: 38, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Settle,
                Action::Close { at: 2 },
                Action::Holon { op: HolonOp::Move, at: 4, other: 7 },
            ],
        ),
        (
            super::page_deleted::NEW_FILE,
            false,
            false,
            Start::FileOnly,
            vec![
                Action::Rest,
                open(0),
                Action::Late { buffer: 0 },
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            super::oracle::UNREADABLE_AS_OPENED,
            false,
            false,
            Start::Both,
            vec![
                open(0),
                open(2),
                typed(0, TextOp::Garble, 0, 0),
                save(0, SaveHow::InPlace),
                open(1),
                typed(2, TextOp::Edit, 1, 0),
                save(2, SaveHow::InPlace),
                typed(2, TextOp::Edit, 0, 0),
                save(2, SaveHow::InPlace),
                save(1, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            super::no_file::NEW_FILE_AT_REMOVED_PATH,
            false,
            false,
            Start::FileOnly,
            vec![
                Action::Crash { back: 0 },
                open(0),
                Action::Type { buffer: 0, op: TextOp::Garble, at: 2, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Settle,
                Action::Answer { at: 0, pick: 0, agent: false, old: false },
                Action::WatchLost,
                Action::Settle,
                open(2),
                Action::Type { buffer: 2, op: TextOp::Append, at: 0, other: 0 },
                Action::Type { buffer: 2, op: TextOp::CutLast, at: 0, other: 0 },
                Action::Crash { back: 0 },
                open(0),
                Action::Crash { back: 0 },
                Action::RunUntil(Kind::View),
                Action::DeletePage,
                open(0),
                Action::DeleteFile,
                Action::Type { buffer: 0, op: TextOp::CutBlock(1), at: 2, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Type { buffer: 0, op: TextOp::InsertCut, at: 4, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Save { buffer: 2, how: SaveHow::EmptyThenWrite },
                open(0),
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Settle,
                Action::Type { buffer: 0, op: TextOp::Add, at: 7, other: 6 },
                Action::Type { buffer: 0, op: TextOp::Edit, at: 33, other: 0 },
                Action::Save { buffer: 0, how: SaveHow::InPlace },
                Action::Deliver { at: 0, double: false },
                Action::Release { at: 0, fault: Fault::None },
            ],
        ),
        (
            super::no_file::LOST_RECORD_ASKS,
            false,
            true,
            Start::Both,
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                end(Kind::Change, Fault::None),
                Action::CrashOldRecords { commits: 1 },
                Action::Rest,
            ],
        ),
    ]
}

/// The first lines of the file, with the whole id of the page.
fn an_old_window_saves_the_page_without_its_lines() -> Vec<Action> {
    vec![
        Action::AtOnce,
        Action::RunUntil(Kind::Read),
        Action::Extra(Extra::FileText { cut: false }),
        Action::ReleaseKind {
            kind: Kind::Read,
            fault: Fault::None,
        },
        Action::Extra(Extra::FileTextGoes),
        Action::Extra(Extra::Pass { ms: 0 }),
        Action::Open { buffer: 0 },
        typed(0, TextOp::SetShown, 0, 0),
        Action::Crash { back: 0 },
        Action::Settle,
        Action::DeletePage,
        Action::ReleaseKind {
            kind: Kind::List,
            fault: Fault::Before,
        },
        typed(0, TextOp::Delete, 14, 0),
        save(0, SaveHow::InPlace),
        Action::Settle,
    ]
}

/// Only the save makes the deleted page again.
#[test]
fn a_deleted_page_comes_back_only_when_an_old_window_saves_it() {
    let saves = an_old_window_saves_the_page_without_its_lines();
    let mut none_saves = saves.clone();
    none_saves.retain(|step| !matches!(step, Action::Save { .. }));
    assert_eq!(none_saves.len() + 1, saves.len());
    for (steps, back) in [(saves, true), (none_saves, false)] {
        let mut last = None;
        run_watched(false, Start::PageOnly, &steps, &mut |case| {
            let world = &case.world;
            last = Some((
                world.store.mem.is_live(&page_id()),
                world.disk.text(FILE).is_some(),
            ));
        })
        .unwrap_or_else(|red| panic!("saved {back}: {red}"));
        assert_eq!(last, Some((back, back)), "saved {back}: page, file");
    }
}

fn waits() -> Vec<(&'static str, bool, Start, Vec<Action>)> {
    vec![
        (
            "an old window saves a deleted page without its lines",
            false,
            Start::PageOnly,
            an_old_window_saves_the_page_without_its_lines(),
        ),
        (
            "both sides type a text above the first line of the page",
            true,
            Start::FileOnly,
            vec![
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::PageTop,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::PageTop,
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::FolderGone,
            ],
        ),
        (
            "a program garbles the file over a text that a take-in had read",
            false,
            Start::FileOnly,
            vec![
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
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
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 5,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 5,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Close { at: 0 },
                Action::CutSlots,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 13,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 17,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 25,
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
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 31,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
            ],
        ),
        (
            "a cut text that was read is refused, and the file shows another one",
            false,
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Hang,
                },
                Action::Holon {
                    op: HolonOp::SetPart,
                    at: 4,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::Rename,
                },
                Action::Undo { buffer: 0 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 2,
                    fault: Fault::None,
                },
                Action::ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 16,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 2,
                    pick: 3,
                    agent: false,
                    old: false,
                },
                Action::Answer {
                    at: 1,
                    pick: 3,
                    agent: true,
                    old: false,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::After,
                },
                Action::Rest,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 24,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 3,
                    fault: Fault::After,
                },
                Action::DeletePage,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 29,
                    other: 0,
                },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 31,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::DeleteCreate,
                },
                Action::Finish { buffer: 1 },
                Action::Undo { buffer: 1 },
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::MoveBlock {
                        n: 3,
                        to: To::Behind,
                    },
                    at: 7,
                    other: 1,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
                Action::Type {
                    buffer: 1,
                    op: TextOp::MoveUnder,
                    at: 6,
                    other: 5,
                },
                Action::Holon {
                    op: HolonOp::SetUnseen,
                    at: 2,
                    other: 3,
                },
                Action::DamageRows(2),
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::DeleteBlock(2),
                    at: 0,
                    other: 3,
                },
                Action::Holon {
                    op: HolonOp::DeleteBlock(3),
                    at: 1,
                    other: 6,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::Holon {
                    op: HolonOp::Delete,
                    at: 1,
                    other: 1,
                },
                Action::Deliver {
                    at: 3,
                    double: false,
                },
                Action::Holon {
                    op: HolonOp::Append,
                    at: 1,
                    other: 7,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::Rename,
                },
                Action::Holon {
                    op: HolonOp::CutLast,
                    at: 1,
                    other: 7,
                },
                Action::CutSlots,
                Action::Release {
                    at: 0,
                    fault: Fault::Before,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::Hang,
                },
                Action::Open { buffer: 1 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Open { buffer: 2 },
                Action::Holon {
                    op: HolonOp::EditBold,
                    at: 5,
                    other: 3,
                },
                Action::Deliver {
                    at: 3,
                    double: true,
                },
                Action::CutSlots,
                Action::Close { at: 3 },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 77,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 77,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
            ],
        ),
        (
            "the row of a slot is lost, and its file is garbled",
            false,
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(2),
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
                Action::Settle,
                Action::CrashOldRecords { commits: 3 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 19,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
            ],
        ),
        (
            "a late word waits in a slot while a job of short calls hangs",
            false,
            Start::Both,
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
                Action::Late { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Advance { ms: 10 },
                Action::ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Hang,
                },
                Action::FolderGone,
            ],
        ),
        (
            "a look at a slot with a second name comes late",
            true,
            Start::Both,
            vec![
                Action::Rest,
                Action::FolderGone,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Extra(Extra::Pass { ms: 20000 }),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                Action::Odd(Odd::PartUnreadable),
                Action::Extra(Extra::Pass { ms: 1000 }),
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 9,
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
                    at: 2,
                    fault: Fault::None,
                },
                Action::Stop,
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 25,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Deliver {
                    at: 3,
                    double: false,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 29,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Lose { at: 3 },
                Action::Stop,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 1,
                },
                Action::Holon {
                    op: HolonOp::AddChild,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::AddChild,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock { n: 2, to: To::Out },
                    at: 5,
                    other: 7,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::DeletePage,
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 47,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Deliver {
                    at: 2,
                    double: false,
                },
                Action::WatchLost,
                Action::ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::After,
                },
                Action::Holon {
                    op: HolonOp::SetHidden,
                    at: 0,
                    other: 5,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 2,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(2),
                    at: 2,
                    other: 2,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Odd(Odd::SecondName),
                Action::ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
                Action::Rest,
            ],
        ),
    ]
}

fn drawn_main() -> Vec<(&'static str, Start, Vec<Action>)> {
    let add = |at| typed(0, TextOp::AddBlock(3), at, 0);
    let open = |buffer| Action::Open { buffer };
    let write = |buffer| save(buffer, SaveHow::InPlace);
    vec![
        (
            "a program empties the file over a word that Holon never read, and Holon's write takes the name before the second half",
            Start::Both,
            vec![
                open(0),
                add(0),
                write(0),
                Action::Rest,
                Action::Settle,
                Action::DeletePage,
                Action::Odd(Odd::SecondName),
                Action::Crash { back: 0 },
                Action::Settle,
                Action::Settle,
                open(0),
                add(0),
                write(0),
                Action::Settle,
                open(0),
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    0,
                ),
                write(0),
                Action::Odd(Odd::SecondName),
                Action::CrashOldRecords { commits: 1 },
                open(1),
                typed(1, TextOp::Edit, 24, 0),
                save(1, SaveHow::EmptyThenWrite),
                Action::Finish { buffer: 1 },
                save(0, SaveHow::EmptyThenWrite),
                open(0),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
            ],
        ),
        (
            "a program cuts the first line and pastes it last, beside two new lines of Holon at the end",
            Start::Both,
            vec![
                open(1),
                typed(1, TextOp::CutBlock(1), 0, 0),
                write(1),
                typed(1, TextOp::InsertCut, 0, 0),
                write(1),
                holon(HolonOp::AddBlock(2), 2, 0),
                Action::Rest,
            ],
        ),
        (
            "an old window saves a word that Holon changed before the file went, and no write landed",
            Start::Both,
            vec![
                open(1),
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                write(1),
                Action::Rest,
            ],
        ),
        (
            "an old window saves a word that Holon changed before the file went, beside another edit",
            Start::Both,
            vec![
                open(1),
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                holon(HolonOp::Edit, 1, 0),
                write(1),
                Action::Rest,
            ],
        ),
        (
            "an old window saves a word that a write of Holon had changed before the file went",
            Start::Both,
            vec![
                open(1),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                holon(HolonOp::Edit, 1, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                write(1),
                Action::Rest,
            ],
        ),
        (
            "an old window types over a word that a write of Holon had changed before the file went",
            Start::Both,
            vec![
                open(1),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                holon(HolonOp::Edit, 1, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                typed(1, TextOp::Edit, 0, 0),
                write(1),
                Action::Rest,
            ],
        ),
        (
            "an old window types a word beside one that a write of Holon had changed before the file went",
            Start::Both,
            vec![
                open(1),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                holon(HolonOp::Edit, 1, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                typed(1, TextOp::Edit, 2, 0),
                write(1),
                Action::Rest,
            ],
        ),
        (
            "an old window saves a word that Holon changed, and an answer made the file again",
            Start::Both,
            vec![
                open(1),
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                Action::Answer {
                    at: 0,
                    pick: 1,
                    agent: false,
                    old: false,
                },
                Action::Rest,
                write(1),
                Action::Rest,
            ],
        ),
        (
            "a late slot text puts a line below another one, then a save moves it to the top",
            Start::FileOnly,
            vec![
                holon(HolonOp::DeleteBlock(2), 0, 0),
                open(2),
                typed(2, TextOp::AddBlock(3), 0, 0),
                write(2),
                Action::Settle,
                open(2),
                typed(2, TextOp::AddChild, 0, 0),
                typed(2, TextOp::AddChild, 0, 0),
                typed(2, TextOp::MoveBlock { n: 2, to: To::Out }, 0, 0),
                write(2),
                Action::Undo { buffer: 2 },
                Action::Rest,
                Action::Late { buffer: 2 },
                open(0),
                add(0),
                write(0),
                Action::Settle,
                open(0),
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::First,
                    },
                    4,
                    0,
                ),
                write(0),
            ],
        ),
        (
            "a line goes below another one and is deleted, and Holon had put a line below it",
            Start::FileOnly,
            vec![
                open(0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                write(0),
                Action::Settle,
                open(0),
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    2,
                    0,
                ),
                write(0),
                holon(HolonOp::AddChild, 7, 0),
                open(0),
                typed(0, TextOp::Delete, 16, 0),
                write(0),
                Action::Settle,
            ],
        ),
        (
            "a line moves in the file, and Holon takes it and its neighbour to the front of the page",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::AddBlock(3), 2, 0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                write(0),
                Action::Settle,
                open(0),
                typed(0, TextOp::AddBlock(3), 5, 0),
                write(0),
                Action::Settle,
                open(0),
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    5,
                    5,
                ),
                holon(
                    HolonOp::MoveBlock {
                        n: 3,
                        to: To::First,
                    },
                    2,
                    0,
                ),
                write(0),
            ],
        ),
        (
            "Holon deletes the page, a window brings it back, and the process ends beside an edit",
            Start::Both,
            vec![
                open(0),
                Action::DeletePage,
                Action::DeleteFile,
                Action::Settle,
                typed(0, TextOp::Edit, 0, 0),
                write(0),
                Action::Settle,
                holon(HolonOp::Edit, 1, 0),
                Action::Crash { back: 0 },
            ],
        ),
        (
            "a person deletes the file beside an open write, and the app stops",
            Start::Both,
            vec![
                holon(HolonOp::Edit, 3, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Crash { back: 0 },
            ],
        ),
        (
            "an old window saves over a word that a slot brought, and Holon had changed the line",
            Start::Both,
            vec![
                open(1),
                typed(1, TextOp::Edit, 0, 0),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                open(0),
                holon(HolonOp::Edit, 1, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 0, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::Settle,
                write(1),
            ],
        ),
        (
            "Holon edits beside an answer and takes the edit back",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::Garble, 0, 0),
                write(0),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                holon(HolonOp::Append, 0, 0),
                Action::Settle,
                holon(HolonOp::CutLast, 0, 0),
            ],
        ),
        (
            "a page with a line that no file can hold is deleted at a start",
            Start::Both,
            vec![
                holon(HolonOp::EditBad, 0, 0),
                Action::Settle,
                Action::Stop,
                Action::DeletePage,
                Action::Settle,
            ],
        ),
        (
            "a line with an old word is cut and pasted before a look, then Holon deletes the page",
            Start::FileOnly,
            vec![
                Action::AtOnce,
                Action::Settle,
                open(0),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::RunUntil(Kind::Change),
                open(0),
                typed(0, TextOp::CutBlock(1), 0, 0),
                write(0),
                typed(0, TextOp::InsertCut, 0, 0),
                write(0),
                Action::DeletePage,
            ],
        ),
        (
            "an old window puts back a word that Holon typed over, before a look at another word",
            Start::Both,
            vec![
                Action::AtOnce,
                open(0),
                typed(0, TextOp::Edit, 0, 0),
                write(0),
                Action::RunUntil(Kind::Apply),
                release(1, Fault::None),
                holon(HolonOp::Edit, 2, 0),
                open(1),
                open(0),
                typed(0, TextOp::Edit, 14, 0),
                save(0, SaveHow::EmptyThenWrite),
                typed(1, TextOp::AddBlock(3), 0, 0),
                Action::Finish { buffer: 0 },
                write(1),
                Action::Settle,
            ],
        ),
        (
            "an old window saves over a new title, and the page goes and comes back",
            Start::Both,
            vec![
                Action::Rest,
                open(0),
                holon(HolonOp::Title, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 0, 0),
                write(0),
                Action::DeletePage,
                Action::PageBack,
            ],
        ),
        (
            "two old texts go into a slot, the first with a line that the second deleted",
            Start::Both,
            vec![
                Action::Rest,
                open(2),
                typed(2, TextOp::AddBlock(3), 0, 0),
                write(2),
                Action::Settle,
                open(2),
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    0,
                ),
                write(2),
                open(0),
                holon(HolonOp::Edit, 12, 0),
                typed(0, TextOp::Delete, 12, 0),
                write(0),
                Action::Settle,
                Action::Late { buffer: 2 },
                Action::Late { buffer: 0 },
            ],
        ),
        (
            "an old text goes into a slot that came off with a text of another window",
            Start::Both,
            vec![
                Action::Rest,
                open(2),
                typed(2, TextOp::Paste, 0, 0),
                open(0),
                typed(0, TextOp::AddBlock(3), 4, 0),
                write(0),
                Action::Settle,
                open(0),
                holon(HolonOp::Edit, 0, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                write(0),
                write(2),
                Action::Settle,
                Action::Late { buffer: 0 },
            ],
        ),
        (
            "an unchanged old window is saved after a crash that lost the last records",
            Start::Both,
            vec![
                Action::Rest,
                open(2),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                Action::Advance { ms: 600100 },
                end(Kind::RemoveSlot, Fault::Before),
                Action::CrashOldRecords { commits: 2 },
                write(2),
            ],
        ),
        (
            "a window moves a line by its old text after its page went and came back",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::AddBlock(3), 1, 0),
                write(0),
                Action::Rest,
                holon(HolonOp::Edit, 0, 0),
                deliver(0, false),
                holon(HolonOp::Edit, 7, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Rest,
                Action::DeletePage,
                Action::PageBack,
                typed(0, TextOp::CutBlock(1), 1, 0),
                write(0),
                typed(0, TextOp::InsertCut, 1, 0),
                write(0),
            ],
        ),
        (
            "Holon adds two lines behind a line that an old window changes with the one before it",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::WatchLost,
                Action::Rest,
                open(0),
                open(1),
                typed(1, TextOp::Edit, 11, 0),
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    0,
                ),
                write(0),
                Action::Rest,
                holon(HolonOp::AddAfter, 1, 0),
                holon(HolonOp::AddAfter, 3, 0),
                write(1),
                Action::Rest,
            ],
        ),
        (
            "a line that the file moved and an old window deleted is back with a word of Holon",
            Start::FileOnly,
            vec![
                open(1),
                typed(1, TextOp::EditBold, 0, 0),
                open(2),
                typed(2, TextOp::AddBlock(3), 4, 0),
                write(2),
                Action::Settle,
                open(2),
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    2,
                    4,
                ),
                write(2),
                holon(HolonOp::LongText, 1, 0),
                write(1),
                Action::Settle,
                Action::Rest,
            ],
        ),
        (
            "a whole text that lacks the last lines has the bytes of a refused cut one",
            Start::Both,
            vec![
                Action::AtOnce,
                open(0),
                add(0),
                add(0),
                write(0),
                Action::Rest,
                typed(0, TextOp::Edit, 0, 0),
                holon(HolonOp::Edit, 0, 0),
                Action::DeletePage,
                Action::Settle,
                typed(0, TextOp::Edit, 11, 0),
                write(0),
                deliver(0, false),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Stop,
                Action::CutSlots,
                typed(0, TextOp::Edit, 19, 0),
                write(0),
                deliver(0, false),
                open(2),
                Action::Settle,
                write(2),
                Action::Settle,
                Action::Rest,
            ],
        ),
        (
            "a deletion in the file stands after an undo in Holon that no look saw",
            Start::Upgraded,
            vec![
                open(0),
                add(0),
                write(0),
                Action::Settle,
                open(0),
                typed(0, TextOp::DeleteBlock(3), 2, 0),
                write(0),
                Action::CrashOldRecords { commits: 1 },
                holon(HolonOp::Delete, 0, 0),
                holon(HolonOp::BringBack, 0, 0),
                open(0),
                add(0),
                write(0),
                Action::Settle,
                Action::Rest,
            ],
        ),
        (
            "a damaged file comes to the path of a lost page, and the page is still asked about",
            Start::FileOnly,
            vec![
                Action::AtOnce,
                open(0),
                typed(0, TextOp::Delete, 2, 0),
                write(0),
                Action::Settle,
                holon(HolonOp::Edit, 0, 0),
                Action::Advance { ms: 10 },
                holon(HolonOp::Edit, 11, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::CutSlots,
                holon(HolonOp::SetTask, 0, 0),
                Action::CrashOldRecords { commits: 1 },
                Action::DeletePage,
                Action::PageBack,
                Action::Settle,
                holon(HolonOp::Edit, 0, 0),
                Action::Crash { back: 0 },
                typed(0, TextOp::Garble, 25, 0),
                write(0),
                Action::Settle,
                Action::Rest,
            ],
        ),
    ]
}

/// Holon moves a line, a person deletes the file, and a window from before
/// saves there. Only what the window changed since the last sync is an edit, so
/// the move of Holon must not go in silence.
fn an_old_window_saves_where_holon_moved_a_line() -> Vec<(String, Start, Vec<Action>, Want)> {
    let moves = |to, at, other| holon(HolonOp::MoveBlock { n: 1, to }, at, other);
    let types = |to, at, other| typed(1, TextOp::MoveBlock { n: 1, to }, at, other);
    [
        (
            "turns two lines, the same text",
            moves(To::First, 1, 0),
            None,
            true,
        ),
        (
            "gives a line another parent, the same text",
            moves(To::Under, 2, 0),
            None,
            true,
        ),
        (
            "turns two lines, a new word",
            moves(To::First, 1, 0),
            Some(typed(1, TextOp::Append, 0, 0)),
            true,
        ),
        (
            "gives a line another parent, a third parent",
            moves(To::Under, 2, 0),
            Some(types(To::Under, 2, 1)),
            false,
        ),
        (
            "turns two lines, a move that makes a ring",
            moves(To::Behind, 2, 1),
            Some(types(To::First, 1, 0)),
            false,
        ),
    ]
    .into_iter()
    .map(|(form, in_holon, in_window, wrong)| {
        let mut steps = vec![
            Action::Open { buffer: 0 },
            typed(0, TextOp::AddBlock(1), 2, 0),
            save(0, SaveHow::InPlace),
            Action::Rest,
            Action::Open { buffer: 1 },
            in_holon,
            Action::RunUntil(Kind::Change),
            Action::DeleteFile,
        ];
        steps.extend(in_window);
        steps.extend([
            save(1, SaveHow::InPlace),
            Action::Extra(Extra::RestAsFileIsWrong(wrong)),
            Action::Rest,
        ]);
        let name = format!("an old window saves where a person deleted the file, Holon {form}");
        (name, Start::Both, steps, Want::Nothing)
    })
    .collect()
}

/// Cases that random runs of a page whose file or records went found.
fn drawn_one_page() -> Vec<(&'static str, Start, Vec<Action>)> {
    vec![
        (
            "a window without ids types over a line while a write has the page off its path",
            Start::Both,
            vec![
                Action::AtOnce,
                open(0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::CutSlots,
                holon(HolonOp::Edit, 0, 0),
                end(Kind::Change, Fault::Hang),
                typed(0, TextOp::Edit, 11, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::WatchLost,
                Action::Rest,
            ],
        ),
        (
            "an old window saves its order after the records lost their last commits",
            Start::Both,
            vec![
                holon(HolonOp::SetShown, 0, 0),
                Action::Rest,
                open(0),
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Follow, Fault::Before),
                holon(
                    HolonOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    4,
                    0,
                ),
                open(0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                open(0),
                typed(0, TextOp::MoveBlock { n: 1, to: To::Last }, 1, 0),
                holon(
                    HolonOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    2,
                    1,
                ),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::DamageRows(0),
                Action::CrashOldRecords { commits: 2 },
                typed(0, TextOp::Edit, 19, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::Rest,
            ],
        ),
        (
            "the person accepts the removal of a line with a value that no file shows",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                open(0),
                typed(0, TextOp::CutBlock(1), 2, 0),
                save(0, SaveHow::InPlace),
                typed(0, TextOp::InsertCut, 5, 0),
                save(0, SaveHow::InPlace),
                open(0),
                holon(HolonOp::Move, 3, 0),
                deliver(0, false),
                open(0),
                holon(HolonOp::Edit, 13, 0),
                typed(0, TextOp::Delete, 13, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Close { at: 0 },
                holon(HolonOp::SetUnseen, 6, 0),
                Action::Stop,
                holon(HolonOp::Edit, 22, 0),
                deliver(0, false),
                typed(0, TextOp::Edit, 25, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::Settle,
                open(0),
                typed(0, TextOp::SetTask, 2, 0),
                holon(HolonOp::SetTask, 2, 0),
                save(0, SaveHow::InPlace),
                open(0),
                holon(HolonOp::Edit, 34, 0),
                typed(0, TextOp::Delete, 34, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                holon(HolonOp::BringBack, 0, 0),
                Action::Lose { at: 0 },
                open(1),
                Action::FolderGone,
                Action::DamageRows(0),
                Action::Lose { at: 0 },
                deliver(0, false),
                release(0, Fault::None),
                Action::Rest,
            ],
        ),
        (
            "an old window saves again what the older records have, after its page went and came back",
            Start::FileOnly,
            vec![
                open(0),
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                release(0, Fault::None),
                typed(0, TextOp::Edit, 6, 0),
                save(0, SaveHow::EmptyThenWrite),
                Action::Finish { buffer: 0 },
                open(2),
                typed(2, TextOp::AddBlock(3), 0, 0),
                save(2, SaveHow::InPlace),
                Action::Settle,
                open(2),
                typed(
                    2,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    0,
                    0,
                ),
                save(2, SaveHow::InPlace),
                open(1),
                typed(1, TextOp::Edit, 17, 0),
                save(1, SaveHow::DeleteCreate),
                deliver(0, false),
                Action::Finish { buffer: 1 },
                Action::Odd(Odd::SecondName),
                release(0, Fault::None),
                Action::DeletePage,
                Action::PageBack,
                Action::CutSlots,
                Action::WatchLost,
                Action::FolderGone,
                save(2, SaveHow::InPlace),
                holon(HolonOp::LongText, 0, 0),
                Action::CrashOldRecords { commits: 3 },
                Action::RunUntil(Kind::Read),
                holon(HolonOp::SetTask, 0, 0),
            ],
        ),
        (
            "a person deletes the file of a deleted page between the halves of a save",
            Start::FileOnly,
            vec![
                open(0),
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::DeletePage,
                typed(0, TextOp::CopyBlock(2), 0, 4),
                typed(0, TextOp::Garble, 10, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::CrashOldRecords { commits: 3 },
                save(0, SaveHow::EmptyThenWrite),
                Action::DeleteFile,
            ],
        ),
        (
            "a cut line comes back with its old text over the word of a slot",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                typed(0, TextOp::Edit, 3, 5),
                Action::WatchLost,
                open(1),
                typed(1, TextOp::Garble, 5, 2),
                Action::CrashOldRecords { commits: 2 },
                Action::FolderGone,
                Action::Stop,
                open(0),
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::RunUntil(Kind::ReadSlot),
                open(1),
                typed(1, TextOp::CutBlock(2), 7, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                typed(1, TextOp::InsertCut, 2, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
            ],
        ),
        (
            "a line is typed over in the file after a crash that lost the take-in of its last text",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                open(1),
                typed(1, TextOp::Edit, 6, 0),
                save(1, SaveHow::EmptyThenWrite),
                Action::Finish { buffer: 1 },
                open(0),
                typed(0, TextOp::AddBlock(3), 0, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                open(0),
                typed(0, TextOp::MoveBlock { n: 1, to: To::Out }, 0, 0),
                save(0, SaveHow::InPlace),
                Action::CrashOldRecords { commits: 3 },
                Action::Odd(Odd::SecondName),
                release(0, Fault::None),
                open(0),
                typed(0, TextOp::Edit, 21, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::DamageRows(0),
            ],
        ),
        (
            "Holon deletes two lines, and an old window without the lines before them brings them back",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 1, 0),
                holon(HolonOp::AddAfter, 2, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 0, 0),
                typed(0, TextOp::Edit, 1, 0),
                typed(0, TextOp::Edit, 2, 0),
                typed(0, TextOp::Edit, 3, 0),
                save(0, SaveHow::InPlace),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 0, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 1, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 2, 0),
                end(Kind::Apply, Fault::None),
                Action::RunUntil(Kind::ApplyDecided),
                Action::Open { buffer: 2 },
                typed(2, TextOp::Unwrap, 5, 0),
                save(0, SaveHow::InPlace),
                holon(HolonOp::MoveUnder, 7, 1),
                deliver(3, false),
                Action::DamagePage {
                    at: 5,
                    lines_gone: true,
                },
                Action::DamageRows(2),
                Action::Settle,
                typed(0, TextOp::Garble, 28, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Answer {
                    at: 2,
                    pick: 3,
                    agent: false,
                    old: false,
                },
                Action::Odd(Odd::PageOpen),
                release(0, Fault::Hang),
                save(2, SaveHow::Rename),
                Action::Open { buffer: 1 },
                typed(1, TextOp::EditBold, 3, 1),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 5, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    5,
                    5,
                ),
                save(0, SaveHow::InPlace),
                holon(HolonOp::SetShown, 0, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                end(Kind::Follow, Fault::Before),
                release(0, Fault::None),
                typed(1, TextOp::Edit, 52, 0),
                save(1, SaveHow::EmptyThenWrite),
                holon(HolonOp::DeleteBlock(2), 5, 6),
                Action::Finish { buffer: 1 },
                Action::Rest,
            ],
        ),
        (
            "the file has a text whole in a kept copy, and a late text of a slot has another order",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 6, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                holon(HolonOp::Edit, 0, 0),
                end(Kind::SaveRecords, Fault::Never),
                Action::Rest,
                Action::CutSlots,
                holon(HolonOp::SetShown, 0, 0),
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 6, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::DeleteBlock(3), 0, 6),
                holon(
                    HolonOp::MoveBlock {
                        n: 3,
                        to: To::First,
                    },
                    6,
                    5,
                ),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 2 },
                typed(2, TextOp::Edit, 27, 0),
                Action::Undo { buffer: 2 },
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 6, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(
                    1,
                    TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    4,
                    6,
                ),
                holon(
                    HolonOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    0,
                    7,
                ),
                save(1, SaveHow::InPlace),
                save(1, SaveHow::Rename),
                Action::Undo { buffer: 1 },
                Action::Open { buffer: 0 },
                Action::Rest,
                holon(HolonOp::Delete, 6, 0),
                save(0, SaveHow::EmptyThenWrite),
                deliver(0, false),
                release(1, Fault::After),
                save(2, SaveHow::EmptyThenWrite),
                Action::DamagePage {
                    at: 6,
                    lines_gone: true,
                },
                release(3, Fault::None),
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Rest,
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                end(Kind::ReadSlot, Fault::Before),
                save(1, SaveHow::Rename),
                Action::Odd(Odd::PartUnreadable),
                deliver(3, false),
                release(2, Fault::Hang),
                holon(HolonOp::Edit, 6, 5),
                Action::Rest,
            ],
        ),
        (
            "Holon moves the line away behind which it put a new one, and the file moved another line",
            Start::FileOnly,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                Action::DeletePage,
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 3, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 2,
                        to: To::First,
                    },
                    3,
                    3,
                ),
                holon(HolonOp::AddChild, 0, 0),
                holon(HolonOp::AddChild, 0, 0),
                holon(HolonOp::MoveBlock { n: 2, to: To::Out }, 6, 4),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(3), 0, 0),
                save(1, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 1 },
                typed(1, TextOp::AddBlock(2), 0, 0),
                holon(
                    HolonOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    5,
                    7,
                ),
                save(1, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "a person deletes the file, and only an order of Holon is in no file",
            Start::BaseNotKnown,
            vec![
                Action::Open { buffer: 0 },
                Action::Late { buffer: 0 },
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock {
                        n: 3,
                        to: To::Under,
                    },
                    at: 0,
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 4,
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
                Action::DeletePage,
                Action::CrashOldRecords { commits: 3 },
                Action::WatchLost,
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 25,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::RunUntil(Kind::Read),
            ],
        ),
        (
            "a line goes from the page, and a late save of an old window shows it unchanged in a slot",
            Start::Both,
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
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 4,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::DeleteBlock(3),
                    at: 1,
                    other: 4,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Late { buffer: 0 },
                Action::Rest,
            ],
        ),
        (
            "two lines go from the page, and an old window sets a property of another line in a slot",
            Start::Both,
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
                    op: TextOp::CutBlock(1),
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Type {
                    buffer: 0,
                    op: TextOp::InsertCut,
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Holon {
                    op: HolonOp::LongText,
                    at: 0,
                    other: 3,
                },
                Action::WatchLost,
                Action::Stop,
                Action::Release {
                    at: 0,
                    fault: Fault::Never,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::SetShown,
                    at: 7,
                    other: 6,
                },
                Action::DamagePage {
                    at: 2,
                    lines_gone: false,
                },
                Action::FolderGone,
                Action::Lose { at: 3 },
                Action::Undo { buffer: 0 },
                Action::Deliver {
                    at: 1,
                    double: false,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 22,
                    other: 0,
                },
                Action::Lose { at: 3 },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 1,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 2,
                    other: 0,
                },
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::ReleaseKind {
                    kind: Kind::ApplyDecided,
                    fault: Fault::Late,
                },
                Action::Open { buffer: 0 },
                Action::EndLate { at: 3 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 5,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::DeleteBlock(2),
                    at: 7,
                    other: 5,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Late { buffer: 1 },
                Action::Rest,
            ],
        ),
        (
            "an old window saves lines that went long ago over the file of a page that Holon deleted",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::View),
                Action::ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                Action::DamagePage {
                    at: 3,
                    lines_gone: false,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::SetTask,
                    at: 0,
                    other: 6,
                },
                Action::Holon {
                    op: HolonOp::SetTask,
                    at: 0,
                    other: 3,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::WatchLost,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 3,
                        to: To::First,
                    },
                    at: 3,
                    other: 1,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::CrashOldRecords { commits: 2 },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::MoveBlock { n: 1, to: To::Last },
                    at: 1,
                    other: 1,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Sleep { ms: 1000 },
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 5,
                    other: 3,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::Late,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 2,
                    fault: Fault::Before,
                },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::SetTask,
                    at: 3,
                    other: 2,
                },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 47,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::DeleteCreate,
                },
                Action::Advance { ms: 5100 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Finish { buffer: 2 },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Deliver {
                    at: 2,
                    double: false,
                },
                Action::Late { buffer: 2 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 58,
                    other: 0,
                },
                Action::Deliver {
                    at: 1,
                    double: false,
                },
                Action::Release {
                    at: 2,
                    fault: Fault::After,
                },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Append,
                    at: 4,
                    other: 0,
                },
                Action::Rest,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 64,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::DeletePage,
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "an old window saves into a slot whose text is no outline",
            Start::Both,
            vec![
                Action::Rest,
                Action::Extra(Extra::PageUnreadable),
                Action::FolderGone,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Extra(Extra::Pass { ms: 20000 }),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                Action::Odd(Odd::PartUnreadable),
                Action::Extra(Extra::Pass { ms: 6000 }),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 10,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Open { buffer: 0 },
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
                Action::Crash { back: 0 },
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::DeleteBlock(2),
                    at: 0,
                    other: 1,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 39,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Action::Finish { buffer: 0 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Open { buffer: 1 },
                Action::DeletePage,
                Action::PageBack,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 48,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 1,
                    agent: false,
                    old: false,
                },
                Action::CutSlots,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 54,
                    other: 0,
                },
                Action::Deliver {
                    at: 1,
                    double: false,
                },
                Action::Rest,
                Action::Late { buffer: 1 },
                Action::Rest,
            ],
        ),
        (
            "a person types over a line that only the lost records had in step",
            Start::PageOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Delete,
                    at: 0,
                    other: 0,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Holon {
                    op: HolonOp::BringBack,
                    at: 0,
                    other: 0,
                },
                Action::Stop,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 12,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 15,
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
                Action::Rest,
                Action::CrashOldRecords { commits: 2 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 21,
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
                Action::Rest,
            ],
        ),
        (
            "a person types over a line of a page whose first record is back",
            Start::Both,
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
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::Finish { buffer: 1 },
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock { n: 1, to: To::Out },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::CrashOldRecords { commits: 3 },
                Action::Odd(Odd::SecondName),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 21,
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
                Action::DamageRows(0),
                Action::Rest,
            ],
        ),
        (
            "a person pastes a cut line over the word that a late save put into it",
            Start::Both,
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
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 5,
                },
                Action::WatchLost,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Garble,
                    at: 5,
                    other: 2,
                },
                Action::CrashOldRecords { commits: 2 },
                Action::FolderGone,
                Action::Stop,
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::RunUntil(Kind::ReadSlot),
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::CutBlock(2),
                    at: 7,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Type {
                    buffer: 1,
                    op: TextOp::InsertCut,
                    at: 2,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::SetTask,
                    at: 6,
                    other: 5,
                },
                Action::Holon {
                    op: HolonOp::SetTask,
                    at: 6,
                    other: 5,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "a page with a property is deleted, and a save brings it back",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::PageShown,
                    at: 0,
                    other: 0,
                },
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::DeletePage,
            ],
        ),
        (
            "org: a page with a second key is deleted, and a save brings it back",
            Start::Both,
            vec![
                Action::Holon {
                    op: HolonOp::PageSecond,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::DeletePage,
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
            ],
        ),
        (
            "org: a save after the sync leaves the keyword that an old window took away",
            Start::Both,
            vec![
                Action::AtOnce,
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
                Action::Holon {
                    op: HolonOp::SetTask,
                    at: 0,
                    other: 7,
                },
                Action::Open { buffer: 0 },
                Action::WatchLost,
                Action::ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 19,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 19,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
            ],
        ),
        (
            "a person accepts the removal of a line whose take-in stopped",
            Start::Upgraded,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Delete,
                    at: 0,
                    other: 0,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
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
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 7,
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
                Action::Save {
                    buffer: 2,
                    how: SaveHow::DeleteCreate,
                },
                Action::DamageRows(0),
                Action::Finish { buffer: 2 },
            ],
        ),
        (
            "a write from the store follows a take-in that stopped",
            Start::Both,
            vec![
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::ReleaseKind {
                    kind: Kind::Follow,
                    fault: Fault::Hang,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 7,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Lose { at: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 11,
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
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::AddBlock(3),
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 6,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::CrashOldRecords { commits: 1 },
                Action::DeletePage,
                Action::PageBack,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 27,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Odd(Odd::SecondName),
                Action::Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 33,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::DeleteCreate,
                },
                Action::Finish { buffer: 2 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::DeletePage,
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Late,
                },
                Action::DeleteFile,
                Action::PageBack,
                Action::EndLate { at: 0 },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Action::Finish { buffer: 0 },
            ],
        ),
        (
            "a write from the store follows a take-in whose decision hangs",
            Start::Both,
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
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 5,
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
                    at: 2,
                    fault: Fault::After,
                },
                Action::Rest,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                },
                Action::Deliver {
                    at: 2,
                    double: false,
                },
                Action::Stop,
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 16,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 16,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Close { at: 2 },
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Delete,
                    at: 1,
                    other: 3,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 24,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::Finish { buffer: 1 },
                Action::Undo { buffer: 1 },
                Action::Deliver {
                    at: 1,
                    double: false,
                },
                Action::FolderGone,
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 2,
                    other: 6,
                },
                Action::Deliver {
                    at: 3,
                    double: false,
                },
                Action::Lose { at: 2 },
                Action::Odd(Odd::SecondName),
                Action::Late { buffer: 2 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 5,
                    other: 3,
                },
                Action::Holon {
                    op: HolonOp::EditBad,
                    at: 1,
                    other: 2,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::Rename,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 40,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::CutSlots,
                Action::Finish { buffer: 2 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Add,
                    at: 6,
                    other: 3,
                },
                Action::Holon {
                    op: HolonOp::DeleteBlock(2),
                    at: 3,
                    other: 1,
                },
                Action::Holon {
                    op: HolonOp::AddBlock(2),
                    at: 5,
                    other: 1,
                },
                Action::CutSlots,
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 1,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 2,
                    other: 0,
                },
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::ReleaseKind {
                    kind: Kind::ApplyDecided,
                    fault: Fault::Hang,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 69,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 2,
                    pick: 4,
                    agent: false,
                    old: false,
                },
                Action::Rest,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 76,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Rest,
            ],
        ),
        (
            "a write from the store follows a take-in whose decision failed",
            Start::Both,
            vec![
                Action::AtOnce,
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
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 1,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 2,
                    other: 0,
                },
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::ReleaseKind {
                    kind: Kind::ApplyDecided,
                    fault: Fault::Late,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    at: 1,
                    other: 7,
                },
                Action::Crash { back: 0 },
                Action::ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::SetTask,
                    at: 2,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::SetTask,
                    at: 2,
                    other: 7,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::CutBlock(1),
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::InsertCut,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::WatchLost,
                Action::DamagePage {
                    at: 1,
                    lines_gone: true,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 1,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 2,
                    other: 0,
                },
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::Apply),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::ReleaseKind {
                    kind: Kind::ApplyDecided,
                    fault: Fault::Before,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 67,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 2,
                    agent: false,
                    old: false,
                },
                Action::Release {
                    at: 2,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::CutSlots,
                Action::Rest,
                Action::Rest,
            ],
        ),
        (
            "a person types over a line, and the page goes and comes back before the read",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 2, 0),
                save(0, SaveHow::InPlace),
                Action::DeletePage,
                Action::PageBack,
                Action::Rest,
            ],
        ),
        (
            "a person types over a line, the page goes and comes back, and a move of the line is two saves",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::SetTask, 0, 0),
                holon(HolonOp::SetTask, 0, 0),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 2 },
                typed(2, TextOp::CutBlock(1), 2, 0),
                save(2, SaveHow::InPlace),
                typed(2, TextOp::InsertCut, 0, 0),
                save(2, SaveHow::InPlace),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 3,
                        to: To::First,
                    },
                    1,
                    2,
                ),
                holon(
                    HolonOp::MoveBlock {
                        n: 1,
                        to: To::First,
                    },
                    1,
                    0,
                ),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::WatchLost,
                Action::RunUntil(Kind::List),
                release(0, Fault::None),
                typed(0, TextOp::Edit, 23, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                holon(HolonOp::Edit, 0, 0),
                Action::DeletePage,
                Action::PageBack,
                Action::Open { buffer: 0 },
                typed(0, TextOp::CutBlock(2), 3, 0),
                save(0, SaveHow::InPlace),
                typed(0, TextOp::InsertCut, 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "the same with a late write of an old window before the page comes back",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::Open { buffer: 0 },
                typed(0, TextOp::SetTask, 0, 0),
                holon(HolonOp::SetTask, 0, 0),
                save(0, SaveHow::InPlace),
                Action::Open { buffer: 2 },
                typed(2, TextOp::CutBlock(1), 2, 0),
                save(2, SaveHow::InPlace),
                typed(2, TextOp::InsertCut, 0, 0),
                save(2, SaveHow::InPlace),
                Action::Open { buffer: 0 },
                typed(0, TextOp::AddBlock(3), 2, 0),
                save(0, SaveHow::InPlace),
                Action::Settle,
                Action::Open { buffer: 0 },
                typed(
                    0,
                    TextOp::MoveBlock {
                        n: 3,
                        to: To::First,
                    },
                    1,
                    2,
                ),
                holon(
                    HolonOp::MoveBlock {
                        n: 1,
                        to: To::First,
                    },
                    1,
                    0,
                ),
                save(0, SaveHow::InPlace),
                Action::Rest,
                Action::WatchLost,
                Action::RunUntil(Kind::List),
                release(0, Fault::None),
                typed(0, TextOp::Edit, 23, 0),
                save(0, SaveHow::InPlace),
                deliver(0, false),
                holon(HolonOp::Edit, 0, 0),
                Action::DeletePage,
                Action::Late { buffer: 2 },
                Action::PageBack,
                Action::Open { buffer: 0 },
                typed(0, TextOp::CutBlock(2), 3, 0),
                save(0, SaveHow::InPlace),
                typed(0, TextOp::InsertCut, 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "an old window puts a word back that Holon typed over, and the records go back to it",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                Action::Open { buffer: 1 },
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                Action::Rest,
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Extra(Extra::Pass { ms: 2000 }),
                typed(1, TextOp::Edit, 1, 0),
                Action::Late { buffer: 1 },
                Action::Extra(Extra::Pass { ms: 0 }),
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                save(1, SaveHow::InPlace),
                Action::CrashOldRecords { commits: 2 },
                Action::Rest,
            ],
        ),
        (
            "an old window puts a word back that Holon typed over, and the records stay",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                Action::Open { buffer: 1 },
                holon(HolonOp::Edit, 0, 0),
                Action::Settle,
                Action::Rest,
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Extra(Extra::Pass { ms: 2000 }),
                typed(1, TextOp::Edit, 1, 0),
                Action::Late { buffer: 1 },
                Action::Extra(Extra::Pass { ms: 0 }),
                typed(0, TextOp::Edit, 1, 0),
                Action::Late { buffer: 0 },
                Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                save(1, SaveHow::InPlace),
                Action::Crash { back: 0 },
                Action::Rest,
            ],
        ),
        (
            "an old window saves the page whose file went, over an edit of Holon that no file had",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Crash { back: 0 },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 3,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Close { at: 0 },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::SetTask,
                    at: 0,
                    other: 0,
                },
                Action::Crash { back: 0 },
                Action::WatchLost,
                Action::Late { buffer: 0 },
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
                Action::Close { at: 0 },
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 6,
                    other: 5,
                },
                Action::Crash { back: 0 },
                Action::Release {
                    at: 3,
                    fault: Fault::None,
                },
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::AddBlock(2),
                    at: 7,
                    other: 1,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::Late,
                },
                Action::Odd(Odd::PageOpen),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 33,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::CutSlots,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::Odd(Odd::SecondName),
                Action::Save {
                    buffer: 2,
                    how: SaveHow::Rename,
                },
                Action::WatchLost,
                Action::Odd(Odd::PartUnreadable),
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 2,
                    op: TextOp::MoveBlock { n: 3, to: To::Last },
                    at: 4,
                    other: 1,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 3,
                    other: 1,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::Before,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 62,
                    other: 0,
                },
                Action::Deliver {
                    at: 2,
                    double: false,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Append,
                    at: 6,
                    other: 4,
                },
                Action::Holon {
                    op: HolonOp::PageShown,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 1,
                    double: false,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::CutLast,
                    at: 6,
                    other: 4,
                },
                Action::Holon {
                    op: HolonOp::Middle,
                    at: 5,
                    other: 6,
                },
                Action::Deliver {
                    at: 2,
                    double: false,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 4,
                    other: 5,
                },
                Action::Holon {
                    op: HolonOp::AddBlock(3),
                    at: 1,
                    other: 3,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::DeleteBlock(3),
                    at: 5,
                    other: 6,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock {
                        n: 3,
                        to: To::Behind,
                    },
                    at: 6,
                    other: 3,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Deliver {
                    at: 2,
                    double: false,
                },
                Action::Sleep { ms: 3600000 },
                Action::Rest,
            ],
        ),
        (
            "an old window types into the page whose file went, and Holon edited the same line before",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::View),
                Action::ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 4,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Settle,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 8,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::CutBlock(1),
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::InsertCut,
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Holon {
                    op: HolonOp::Title,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 17,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Holon {
                    op: HolonOp::SetTask,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 23,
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
                Action::DamageRows(0),
                Action::Rest,
            ],
        ),
        (
            "the file puts a line below another one, and Holon moves the two past each other",
            Start::Both,
            vec![
                Action::Rest,
                Action::FolderGone,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Extra(Extra::Pass { ms: 20000 }),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                Action::Odd(Odd::PartUnreadable),
                Action::Extra(Extra::Pass { ms: 0 }),
                Action::Holon {
                    op: HolonOp::SetHidden,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Under,
                    },
                    at: 3,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock {
                        n: 2,
                        to: To::First,
                    },
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "Holon types and takes it back after a person deleted the file",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::DeletePage,
                Action::Advance { ms: 10 },
                Action::PageBack,
                Action::Odd(Odd::PageOpen),
                Action::Stop,
                Action::DeletePage,
                Action::PageBack,
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 15,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Holon {
                    op: HolonOp::Delete,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::Append,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::CutLast,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::BringBack,
                    at: 0,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Rest,
            ],
        ),
        (
            "both sides move one line, and the file moves it to another place",
            Start::FileOnly,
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock { n: 1, to: To::Last },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock { n: 1, to: To::Out },
                    at: 0,
                    other: 6,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "the records go back over the deletion of a page, and its file brings it back",
            Start::FileOnly,
            vec![
                Action::DeletePage,
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 2,
                    fault: Fault::None,
                },
                Action::CrashOldRecords { commits: 3 },
                Action::Rest,
            ],
        ),
        (
            "Holon brings a line back that it deleted beside a late take-in",
            Start::NotesLost,
            vec![
                Action::AtOnce,
                Action::Release {
                    at: 2,
                    fault: Fault::Before,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 4,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Holon {
                    op: HolonOp::Title,
                    at: 0,
                    other: 0,
                },
                Action::Stop,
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
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 15,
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
                Action::EndLate { at: 0 },
                Action::Holon {
                    op: HolonOp::Delete,
                    at: 2,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::BringBack,
                    at: 0,
                    other: 0,
                },
                Action::DamageRows(0),
                Action::DamageRows(0),
                Action::Rest,
            ],
        ),
        (
            "Holon only deletes a line after a person deleted the file",
            Start::Both,
            vec![
                Action::AtOnce,
                Action::DeletePage,
                Action::Advance { ms: 10 },
                Action::PageBack,
                Action::Odd(Odd::PageOpen),
                Action::Stop,
                Action::DeletePage,
                Action::PageBack,
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 15,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Holon {
                    op: HolonOp::Delete,
                    at: 0,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Rest,
            ],
        ),
        (
            "an older record tells a refusal again that was over",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::View),
                Action::ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                Action::Settle,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::CutBlock(1),
                    at: 2,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::InsertCut,
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::CrashOldRecords { commits: 2 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
            ],
        ),
        (
            "the row of a slot goes with the lost records, and its text waits for nothing",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::ClearShown,
                    at: 0,
                    other: 0,
                },
                Action::Stop,
                Action::WatchLost,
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
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::CrashOldRecords { commits: 3 },
                Action::Rest,
            ],
        ),
        (
            "the folder comes back before its failure is told",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 0,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::FolderGone,
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Sleep { ms: 1000 },
                Action::Rest,
            ],
        ),
        (
            "a program saves an empty text after its page and its file went",
            Start::Both,
            vec![
                Action::Rest,
                Action::Open { buffer: 1 },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::Open { buffer: 0 },
                Action::Finish { buffer: 1 },
                Action::Rest,
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "a late word in a slot over an old one, a text that cannot be read, and an old window",
            Start::IdlessNoBase,
            vec![
                Action::AtOnce,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 2,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Hang,
                },
                Action::Stop,
                Action::Rest,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 0,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::DeletePage,
                Action::PageBack,
                Action::DeletePage,
                Action::PageBack,
                Action::Holon {
                    op: HolonOp::AddBlock(2),
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::RunUntil(Kind::ReadSlot),
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Unwrap,
                    at: 2,
                    other: 0,
                },
                Action::DamageRows(0),
                Action::WatchLost,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Garble,
                    at: 28,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "an old window puts a word back, another window types over it, and the page and its file go",
            Start::FileOnly,
            vec![
                Action::Crash { back: 0 },
                Action::Open { buffer: 1 },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Action::Finish { buffer: 0 },
                Action::Open { buffer: 2 },
                Action::Late { buffer: 0 },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::CutBlock(1),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Type {
                    buffer: 0,
                    op: TextOp::InsertCut,
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::RunUntil(Kind::Read),
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::AddAfter,
                    at: 0,
                    other: 0,
                },
                Action::Sleep { ms: 1000 },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Save {
                    buffer: 2,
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
                Action::Late { buffer: 2 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        (
            "a file in the path of a word of Holon, away under a write and saved again as in its kept copy",
            Start::Both,
            vec![
                Action::Rest,
                Action::FolderGone,
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Extra(Extra::Pass { ms: 20000 }),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                Action::Odd(Odd::PartUnreadable),
                Action::Extra(Extra::Pass { ms: 0 }),
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 9,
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
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 13,
                    other: 0,
                },
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::CutSlots,
                Action::Rest,
            ],
        ),
        (
            "a word of a window beside lines cut and pasted, stops and late saves",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 6,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::Open { buffer: 2 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 0,
                    other: 0,
                },
                Action::Settle,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 9,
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
                Action::RunUntil(Kind::Read),
                Action::Stop,
                Action::WatchLost,
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Holon {
                    op: HolonOp::SetUnseen,
                    at: 0,
                    other: 0,
                },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 5,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 0,
                    other: 5,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 25,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 25,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 3,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveBlock {
                        n: 3,
                        to: To::Under,
                    },
                    at: 0,
                    other: 3,
                },
                Action::Holon {
                    op: HolonOp::MoveBlock {
                        n: 1,
                        to: To::Behind,
                    },
                    at: 2,
                    other: 2,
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
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 52,
                    other: 0,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 52,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Close { at: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 59,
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
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Close { at: 0 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Settle,
                Action::Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 67,
                    other: 0,
                },
                Action::Save {
                    buffer: 2,
                    how: SaveHow::DeleteCreate,
                },
                Action::Finish { buffer: 2 },
                Action::Rest,
            ],
        ),
        (
            "a page made in Holon, deleted, and saved again by three windows",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::View),
                Action::ReleaseKind {
                    kind: Kind::View,
                    fault: Fault::Before,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Advance { ms: 10 },
                Action::Stop,
                Action::Open { buffer: 2 },
                Action::Crash { back: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::RunUntil(Kind::LookAtSlot),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::RunUntil(Kind::FreeSlot),
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 16,
                    other: 0,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Type {
                    buffer: 2,
                    op: TextOp::Edit,
                    at: 19,
                    other: 0,
                },
                Action::RunUntil(Kind::FreeSlot),
                Action::Undo { buffer: 2 },
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 23,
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
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::DeletePage,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::DeleteFile,
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::Rename,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::Rename,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::AddBlock(3),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::MoveBlock {
                        n: 2,
                        to: To::Behind,
                    },
                    at: 1,
                    other: 1,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
        (
            "a save in two halves, with a late write of Holon between them",
            Start::Both,
            vec![
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::AddBlock(3),
                    at: 0,
                    other: 0,
                },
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
                Action::Holon {
                    op: HolonOp::Prepend,
                    at: 0,
                    other: 0,
                },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Late,
                },
                Action::Open { buffer: 1 },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Edit,
                    at: 10,
                    other: 0,
                },
                Action::Save {
                    buffer: 1,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::EndLate { at: 0 },
                Action::Finish { buffer: 1 },
                Action::Rest,
            ],
        ),
        (
            "a late save under a line that is cut and pasted",
            Start::FileOnly,
            vec![
                Action::WatchLost,
                Action::Advance { ms: 10 },
                Action::DeletePage,
                Action::PageBack,
                Action::DeletePage,
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Delete,
                    at: 10,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Settle,
                Action::Close { at: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 17,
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
                Action::Open { buffer: 0 },
                Action::Holon {
                    op: HolonOp::Edit,
                    at: 0,
                    other: 0,
                },
                Action::Rest,
                Action::Type {
                    buffer: 0,
                    op: TextOp::Edit,
                    at: 1,
                    other: 0,
                },
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600100 },
                Action::RunUntil(Kind::ReadSlot),
                Action::Open { buffer: 0 },
                Action::Type {
                    buffer: 0,
                    op: TextOp::CutBlock(1),
                    at: 1,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Type {
                    buffer: 0,
                    op: TextOp::InsertCut,
                    at: 0,
                    other: 0,
                },
                Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                },
                Action::Rest,
            ],
        ),
    ]
}

/// Holon types over a line, an old window saves the old text of it, and the
/// records go back by so many commits before or after that save.
fn an_old_window_and_old_records(
    commits: usize,
    saves_after: bool,
) -> (String, Start, Vec<Action>, Want) {
    let mut steps = vec![
        Action::Rest,
        Action::Open { buffer: 0 },
        holon(HolonOp::LongText, 0, 0),
        Action::Rest,
        typed(0, TextOp::Edit, 1, 0),
        save(0, SaveHow::InPlace),
        Action::CrashOldRecords { commits },
        Action::Rest,
    ];
    if saves_after {
        steps.swap(5, 6);
    }
    let order = if saves_after { "after" } else { "before" };
    let name = format!("an old window over a text of Holon {order} {commits} commits are lost");
    (name, Start::Both, steps, Want::Nothing)
}

/// Holon types over a line, the records go back by so many commits, and an old
/// window saves the old text in two halves. The second half is the save.
fn an_old_window_saves_in_two_halves_after_old_records(
    commits: usize,
) -> (String, Start, Vec<Action>, Want) {
    let steps = vec![
        Action::Rest,
        Action::Open { buffer: 0 },
        holon(HolonOp::Edit, 0, 0),
        Action::Rest,
        Action::CrashOldRecords { commits },
        holon(HolonOp::Edit, 1, 0),
        save(0, SaveHow::EmptyThenWrite),
        Action::Rest,
    ];
    let name = format!("an old window saves in two halves after {commits} commits are lost");
    (name, Start::Both, steps, Want::Nothing)
}

/// The last sync has what one window typed, a person deletes the file, and a
/// window from before saves its old text there (#2082).
fn an_old_window_saves_where_a_file_was_deleted(op: TextOp) -> (String, Start, Vec<Action>, Want) {
    let steps = vec![
        Action::Rest,
        Action::Open { buffer: 1 },
        Action::Open { buffer: 0 },
        typed(0, op, 0, 0),
        save(0, SaveHow::InPlace),
        Action::Rest,
        holon(HolonOp::Edit, 1, 0),
        Action::RunUntil(Kind::Change),
        Action::DeleteFile,
        save(1, SaveHow::InPlace),
        Action::Rest,
    ];
    let name = format!("an old window saves over {op:?} where a person deleted the file");
    (name, Start::Both, steps, Want::Nothing)
}

/// As above beside an open write, which takes the old text into its slot. The
/// page is deleted and brought back before a read of the slot.
fn an_old_window_saves_into_the_slot_of_an_open_write() -> (String, Start, Vec<Action>, Want) {
    let steps = vec![
        Action::Rest,
        Action::Open { buffer: 0 },
        holon(HolonOp::Edit, 1, 0),
        Action::Rest,
        holon(HolonOp::Edit, 0, 0),
        Action::RunUntil(Kind::Change),
        Action::DeleteFile,
        save(0, SaveHow::InPlace),
        end(Kind::Change, Fault::None),
        Action::DeletePage,
        Action::PageBack,
        Action::Rest,
    ];
    let name = "an old text where a person deleted the file goes into the slot of an open write";
    (name.into(), Start::Both, steps, Want::Nothing)
}

/// The text of the page is no outline, refused, and good again; then the
/// records go back by so many commits, to one that has the refusal.
fn older_records_tell_a_refusal_again(commits: usize) -> (String, Start, Vec<Action>, Want) {
    let steps = vec![
        Action::Rest,
        Action::Open { buffer: 0 },
        typed(0, TextOp::Garble, 1, 0),
        save(0, SaveHow::InPlace),
        Action::Rest,
        Action::Undo { buffer: 0 },
        save(0, SaveHow::InPlace),
        Action::Rest,
        Action::CrashOldRecords { commits },
        Action::RunUntil(Kind::Read),
        Action::Rest,
    ];
    let name = format!("a refusal that was over is told again after {commits} lost commits");
    (name, Start::Both, steps, Want::Nothing)
}

/// Holon deletes a page with a property, and a save of the page keeps it: the
/// property comes back with the page.
fn a_property_of_a_page_that_a_save_keeps(save_first: bool) -> (String, Start, Vec<Action>, Want) {
    let mut steps = vec![
        holon(HolonOp::PageShown, 0, 0),
        Action::Rest,
        Action::Open { buffer: 0 },
        typed(0, TextOp::Edit, 1, 0),
        Action::DeletePage,
        save(0, SaveHow::InPlace),
        Action::Rest,
    ];
    if save_first {
        steps.swap(4, 5);
    }
    let order = if save_first { "before" } else { "after" };
    let name = format!("a save {order} the deletion in Holon keeps a page with a property");
    (name, Start::Both, steps, Want::Nothing)
}

/// Deleted pages that live again, and notices that end before the rest.
fn deleted_pages_and_short_notices() -> Vec<(String, Start, Vec<Action>, Want)> {
    let deliver = Action::Deliver {
        at: 0,
        double: false,
    };
    let old_records = |commits| Action::CrashOldRecords { commits };
    let refuse = |kind, fault| Action::ReleaseKind { kind, fault };
    let cases = [
        (
            "a page is deleted in Holon after its lost file, and an old window saves it",
            Start::PageOnly,
            vec![
                Action::Rest,
                Action::Open { buffer: 1 },
                holon(HolonOp::Edit, 3, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                deliver.clone(),
                Action::Rest,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Action::DeletePage,
                typed(1, TextOp::Edit, 14, 0),
                save(1, SaveHow::EmptyThenWrite),
                Action::Rest,
            ],
        ),
        (
            "a person takes the file off before the removal of Holon, and an old window saves it",
            Start::BaseNotKnown,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                Action::DeletePage,
                Action::RunUntil(Kind::View),
                Action::DeleteFile,
                Action::Settle,
                typed(0, TextOp::SetTask, 0, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
            ],
        ),
        (
            "a page is deleted in Holon after a crash that lost all its records",
            Start::FileOnly,
            vec![
                Action::Rest,
                old_records(3),
                Action::DeletePage,
                Action::Rest,
            ],
        ),
        (
            "a page is deleted in Holon after a crash that lost the record of a save",
            Start::FileOnly,
            vec![
                Action::Rest,
                Action::Open { buffer: 0 },
                typed(0, TextOp::Edit, 1, 0),
                save(0, SaveHow::InPlace),
                Action::Rest,
                old_records(2),
                Action::DeletePage,
                Action::Rest,
            ],
        ),
        (
            "older records tell a refusal of the slot folder again",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::FreeSlot),
                refuse(Kind::FreeSlot, Fault::Never),
                holon(HolonOp::AddAfter, 1, 0),
                Action::Rest,
                old_records(1),
                Action::Rest,
            ],
        ),
        (
            "a crash takes back the deletion of a page that went at a start",
            Start::PageOnly,
            vec![
                Action::Rest,
                Action::Stop,
                Action::DeletePage,
                refuse(Kind::Change, Fault::Before),
                Action::Crash { back: 1 },
                Action::Rest,
            ],
        ),
    ];
    cases
        .map(|(name, start, steps)| (name.to_string(), start, steps, Want::Nothing))
        .into()
}

/// A program garbles the page file, and a person answers to write it again from
/// the store. The person deletes the file just before the answer exchanges it.
/// `fails`: that is the second try of the answer.
fn the_file_goes_while_an_answer_writes_over_it(fails: bool) -> (String, Start, Vec<Action>, Want) {
    let mut steps = vec![
        Action::Rest,
        open(0),
        typed(0, TextOp::Garble, 4, 0),
        save(0, SaveHow::InPlace),
        Action::Settle,
        Action::Answer {
            at: 0,
            pick: 0,
            agent: false,
            old: false,
        },
    ];
    steps.extend(fails.then(|| end(Kind::View, Fault::Before)));
    steps.extend([
        Action::RunUntil(Kind::Change),
        holon(HolonOp::Edit, 0, 0),
        Action::DeleteFile,
        Action::Settle,
        Action::Rest,
    ]);
    let again = if fails { ", at its second try" } else { "" };
    let name = format!("a file goes just before an answer writes over it{again}");
    (name, Start::Both, steps, Want::Nothing)
}

/// Assures that a page has an end when a person deletes its refused file while
/// an answer writes over it: one told copy has the refused text, and a question
/// about the page tells the word that Holon typed.
// Example, not a PBT: the property draws these steps; this pins their end.
#[test]
fn a_page_ends_when_its_refused_file_goes_before_an_answer_writes_over_it() {
    for (org, fails) in [(false, false), (false, true), (true, false), (true, true)] {
        let (name, start, steps, _) = the_file_goes_while_an_answer_writes_over_it(fails);
        let mut last = None;
        run_watched(org, start, &steps, &mut |case| {
            let copies = (case.notices_at_rest.iter())
                .filter(|n| matches!(n.what, What::KeptCopy { .. }))
                .count();
            let asked = (case.notices_at_rest.iter()).any(|n| {
                n.question
                    .as_ref()
                    .is_some_and(|q| matches!(q.asked, Asked::Page(_)))
            });
            let word = store_words(&case.world.store, &page_id()).contains("w5");
            last = Some((copies, asked, word));
        })
        .unwrap_or_else(|red| panic!("org {org}, {name}: {red}"));
        assert_eq!(last, Some((1, true, true)), "org {org}, {name}");
    }
}

/// Which side has one more word than the text of a stopped take-in.
#[derive(Debug, Clone, Copy)]
enum More {
    HolonBefore,
    HolonAfter,
    FileAfter,
}

/// A stop leaves a typed word in the saved store and in the file, but not in
/// the last sync, and one side has a word more. A merge that takes the word
/// from both sides has it two times.
fn a_word_of_both_sides_after_a_stop(more: More) -> (String, Start, Vec<Action>, Want) {
    let append = || [typed(0, TextOp::Append, 0, 0), save(0, SaveHow::InPlace)];
    let mut steps = vec![open(0)];
    steps.extend(append());
    steps.extend(matches!(more, More::HolonBefore).then(|| holon(HolonOp::Prepend, 0, 0)));
    steps.extend([
        end(Kind::Apply, Fault::None),
        end(Kind::Save, Fault::None),
        Action::RunUntil(Kind::SaveRecords),
        Action::Crash { back: 0 },
    ]);
    match more {
        More::HolonBefore => {}
        More::HolonAfter => steps.push(holon(HolonOp::Append, 0, 0)),
        More::FileAfter => steps.extend(append()),
    }
    steps.push(Action::Rest);
    (
        format!("a stop after a saved take-in, one more word: {more:?}"),
        Start::Both,
        steps,
        Want::Nothing,
    )
}

/// A window that was opened before a word of Holon gets a new word at line `at`
/// and saves over it, before the last sync has the word of Holon.
fn an_old_window_types_beside_a_word_of_holon(
    (at, in_the_write): (usize, bool),
) -> (String, Start, Vec<Action>, Want) {
    let mut steps = vec![open(0), holon(HolonOp::Edit, 0, 0)];
    steps.extend(in_the_write.then_some(Action::RunUntil(Kind::Change)));
    steps.extend([
        typed(0, TextOp::Edit, at, 0),
        save(0, SaveHow::InPlace),
        Action::Rest,
    ]);
    let name = format!("an old window types in line {at} and saves, write open: {in_the_write}");
    (name, Start::Both, steps, Want::Nothing)
}

pub fn cases() -> Vec<(String, Start, Vec<Action>, Want)> {
    (drawn()
        .into_iter()
        .chain(drawn_main())
        .chain(drawn_one_page()))
    .map(|(name, start, steps)| (name.to_string(), start, steps, Want::Nothing))
    .chain([GivenAt::View, GivenAt::Lock, GivenAt::Slot].map(a_word_goes_from_the_file_to_holon))
    .chain([(
        "a word is typed again as synced".to_string(),
        Start::Both,
        a_word_is_typed_again(None),
        Want::Nothing,
    )])
    .chain(a_refused_text_beside_the_question())
    .chain([false, true].map(the_file_goes_while_an_answer_writes_over_it))
    .chain(an_old_window_saves_where_holon_moved_a_line())
    .chain([false, true].map(a_property_of_a_page_that_a_save_keeps))
    .chain((1..4).map(an_old_window_saves_in_two_halves_after_old_records))
    .chain(
        [TextOp::PageShown, TextOp::Edit, TextOp::AddBlock(3)]
            .map(an_old_window_saves_where_a_file_was_deleted),
    )
    .chain([an_old_window_saves_into_the_slot_of_an_open_write()])
    .chain(
        [More::HolonBefore, More::HolonAfter, More::FileAfter]
            .map(a_word_of_both_sides_after_a_stop),
    )
    .chain(
        [(0, false), (0, true), (1, false), (1, true)]
            .map(an_old_window_types_beside_a_word_of_holon),
    )
    .chain(deleted_pages_and_short_notices())
    .chain((1..4).map(older_records_tell_a_refusal_again))
    .chain((1..4).flat_map(|n| [false, true].map(|after| an_old_window_and_old_records(n, after))))
    .collect()
}
