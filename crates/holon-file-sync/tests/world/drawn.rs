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

fn typed(buffer: usize, op: TextOp, at: usize, other: usize) -> Action {
    Action::Type {
        buffer,
        op,
        at,
        other,
    }
}

fn holon(op: HolonOp, at: usize, other: usize) -> Action {
    Action::Holon { op, at, other }
}

fn save(buffer: usize, how: SaveHow) -> Action {
    Action::Save { buffer, how }
}

fn end(kind: Kind, fault: Fault) -> Action {
    Action::ReleaseKind { kind, fault }
}

fn release(at: usize, fault: Fault) -> Action {
    Action::Release { at, fault }
}

fn deliver(at: usize, double: bool) -> Action {
    Action::Deliver { at, double }
}

const LOST_ROW_WITH_THE_OLD_TITLE: &str = "the lost records had the row of a slot whose text has the title from before Holon gave a new one";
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

fn drawn_main() -> Vec<(&'static str, Start, Vec<Action>)> {
    let add = |at| typed(0, TextOp::AddBlock(3), at, 0);
    let open = |buffer| Action::Open { buffer };
    let write = |buffer| save(buffer, SaveHow::InPlace);
    vec![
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

/// The text of the page is no outline, refused, and good again; then the records go back by
/// so many commits, to one that has the refusal.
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

pub fn cases() -> Vec<(String, Start, Vec<Action>, Want)> {
    (drawn()
        .into_iter()
        .chain(drawn_main())
        .chain(drawn_one_page()))
    .map(|(name, start, steps)| (name.to_string(), start, steps, Want::Nothing))
    .chain([the_answer_gives_the_last_sync_back()])
    .chain([GivenAt::View, GivenAt::Lock, GivenAt::Slot].map(a_word_goes_from_the_file_to_holon))
    .chain([(
        "a word is typed again as synced".to_string(),
        Start::Both,
        a_word_is_typed_again(None),
        Want::Nothing,
    )])
    .chain(a_refused_text_beside_the_question())
    .chain(an_old_window_saves_where_holon_moved_a_line())
    .chain([false, true].map(a_property_of_a_page_that_a_save_keeps))
    .chain((1..4).map(an_old_window_saves_in_two_halves_after_old_records))
    .chain(
        [TextOp::PageShown, TextOp::Edit, TextOp::AddBlock(3)]
            .map(an_old_window_saves_where_a_file_was_deleted),
    )
    .chain([an_old_window_saves_into_the_slot_of_an_open_write()])
    .chain((1..4).map(older_records_tell_a_refusal_again))
    .chain((1..4).flat_map(|n| [false, true].map(|after| an_old_window_and_old_records(n, after))))
    .collect()
}
