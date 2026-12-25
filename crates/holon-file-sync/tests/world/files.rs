//! A vault with several page files: the driver of the real core, the steps of
//! the persons and of the machine. The judge is in [`judge`].
//!
//! LEFT OUT: a program that saves a text that it read before another change of
//! the file; damaged and refused texts; a disk that cannot exchange names.

mod answers;
mod blocks;
mod called_lost;
mod cases;
mod check;
mod cut_later;
mod draw;
pub mod fields;
mod half_saves;
mod harvest;
mod judge;
mod judged;
mod replay2;
mod ledger;
mod names;
mod new_names;
mod old_faults;
mod orders;
mod other_ends;
mod ops_table;
mod own_write;
mod slots;
mod together;
mod undo;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::Effect;
use holon_file_sync::Event;
use holon_file_sync::FileSync;
use holon_file_sync::Now;
use holon_file_sync::Ports;
use holon_file_sync::carry_out;
use holon_file_sync::decide::Job;
use holon_file_sync::file_port::ListError;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::ListedKind;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::Listing;
use holon_file_sync::net::EffectId;
use holon_file_sync::net::Work;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::Question;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::Cause;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Hidden;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::TakenText;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::run::Ended;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use judge::Broken;
use judge::Excused;
use judge::Seen;
use judge::VaultFile;
use judge::judge;
use ledger::Landed;
use ledger::Ledger;
use ledger::Line;
use ledger::Side;
use ledger::View;
use ledger::copy_key;
use ledger::new_key;
use ledger::tokens;

use super::calls::Call;
use super::calls::Hub;
use super::calls::Kind;
use super::calls::Reply;
use super::calls::SimPorts;
use super::disk::Fault;
use super::disk::SimDisk;
use super::disk::Stage;
use super::editors::BACK_BEFORE_THE_FILE;
use super::editors::BACK_BESIDE_AN_EDIT;
use super::editors::BACK_WITH_BELOW;
use super::editors::HolonOp;
use super::editors::back_with_all_below;
use super::editors::holon_writes;
use super::editors::page_lines;
use super::editors::with_more;
use super::format::IMAGE;
use super::format::Outline;
use super::format::OutlineLine;
use super::format::SHOWN;
use super::format::SOURCE;
use super::format::UNHELD;
use super::format::WordMerge;
use super::format::hidden;
use super::format::is_block_text;
use super::format::is_org;
use super::format::read_outline;
use super::format::root;
use super::format::shown_part;
use super::format::shown_text;
use super::format::shown_title;
use super::format::shows_id;
use super::format::use_org;
use super::format::write_outline;
use super::oracle::word_list;
use super::oracle::words_in;
use super::org::org_block;
use super::org::split_keyword;
use super::org::write_org_over;
use super::page_deleted::lacks_known;
use super::property::format;
use super::records::SimRecords;
use super::store::SimStore;
use super::store::StoreState;
use super::store::Told;
use super::store::page_tag;

pub const EDIT_LOST: &str = "only the lost store had the edit of Holon";
/// A person took the old file of the line away, so Holon finds a page without a
/// file.
pub const LINE_LOST: &str = "only the lost store had a page as a line";
const HIDDEN_LOST: &str = "only the lost store had the hidden value";
/// COUNT: row 22 without an id in the file.
pub const NO_ID_DELETED_AND_MOVED: &str = "a person moves a line without an id that Holon deleted";
const HIDDEN_LOST_WITH_RECORDS: &str = "only the lost records had the hidden value";
/// In an order: the last of the things that wait.
const LAST: usize = 99;
const STEP_GUARD: usize = 3_000;
/// Counts the store calls after which a page stands below no deleted line.
const LEFT: &str = "a page left a deleted line";
/// Limit #2082: the page lived on without a file, and the file that comes is older.
pub const OLDER_AT_A_FREE_PATH: &str =
    "a file with an older text than the last sync came to a page without a file";
pub const MOVED_WITHOUT_A_WORD: &str =
    "Holon moved a line after a person took a word out of it in its file";
/// The slow listing comes each 300 s.
const REST: Duration = Duration::from_secs(400);
/// The cut took a word of Holon that the pasted text lacks.
pub const OLDER_AFTER_A_STOP: &str =
    "a stop lost the word, and an older text came before Holon read it again";
/// REPLACEDBYCOPY1987: a person gave an older copy of a page the path of its file.
/// What stood only in the file that went is removed by this person.
pub const REPLACED_BY_COPY: &str = "a word stood only in a file that a person replaced by its copy";
pub const PASTED_OLDER: &str = "a carried line came in with an older text";
const OPEN_OVER_SYNCED: &str =
    "#2082: an old window saves over a word of Holon that the last sync has";
const OPEN_OVER_LANDED: &str =
    "#2082: an old window saves over a word of Holon that stands at the path, before the last sync has it";
pub const TYPED_OVER_MOVED: &str =
    "a person typed over a word of a line in its old file, and its new file showed the word too";
pub const PASTED_OVER_LANDED: &str =
    "#2082: a line carried with the text of an old window lacks a word of Holon that stood at the path, before the last sync has it";
const OPEN_OVER_PERSON: &str =
    "OLDWINDOWOVERPERSON1987: an old window saves over a word of a person that Holon had taken in";
const OPEN_OVER_READ: &str =
    "READISKEPT1987: an old window saves over a word of Holon that its line of the store does not have";
/// A take-in that ran beside the removal saves the row of the slot again.
const SLOT_AGAIN: &str = "the row of a removed slot is saved again";
const COPY_IN_SLOT: &str = "a copy is cut while a slot shows it";
const LAST_PART: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// One word more at the end of the line.
    Append,
    /// Another text for the line.
    Replace,
    /// All words of the line go, the line stays.
    CutWords,
    /// A new line behind it.
    Add,
    AddBelow,
    /// The line with all below it.
    Delete,
    /// A field of the line that is no word of its title.
    Field(fields::Field),
    /// Only in Holon: the user undoes the deletion of a line of this page, and
    /// all that went with it is back.
    BringBack,
}

/// In the name of each conflict file of a program that syncs folders.
const CONFLICT: &str = ".sync-conflict-";

/// The files are paths; a step whose file or line is not there does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// A person changes line `at` of a file.
    Edit(&'static str, Op, usize),
    Carry(Carried),
    /// A person puts a new block that is no headline directly below line `at`
    /// of a file.
    PutBlock(&'static str, usize, BlockKind),
    /// The same in Holon below line `at` of a page: before the other lines
    /// there, or behind them.
    HolonBlock(&'static str, usize, bool, BlockKind),
    PasteBlock(PastedBlock),
    Rename(&'static str, &'static str),
    Exchange(&'static str, &'static str),
    CopyFile(&'static str, &'static str),
    DeleteFile(&'static str),
    /// All page files go at one moment.
    AllGo,
    /// A person makes a file with two lines, with this id of a page or without
    /// one.
    NewFile(&'static str, Option<&'static str>),
    RenameFolder(&'static str, &'static str),
    /// Nobody can read the file, or everybody can again.
    Readable(&'static str, bool),
    /// A program that syncs folders puts a conflict file with one more line
    /// beside the file, or all of them go again.
    Conflict(&'static str, bool),
    /// A cloud drive leaves only a placeholder of the file here, or brings all
    /// files back.
    Placeholder(&'static str, bool),
    /// Nobody can list the folder, or everybody can again.
    Closed(&'static str, bool),
    /// The folder has its own disk. It goes, and the folder is there and empty,
    /// or it comes back.
    DiskAway(&'static str, bool),
    /// The user closes the notice that so many pages went with the folder.
    CloseEmptied(&'static str, usize),
    /// A program adds a word to line `at` of a file and saves by a temporary
    /// file and a rename. `true`: the new file has the number of the file that
    /// a person took away last.
    SaveByRename(&'static str, usize, bool),
    /// A person changes line `at` of a page in Holon.
    Holon(&'static str, Op, usize),
    /// Holon moves line `at` of the first page behind line `to_at` of the
    /// second one.
    Move {
        page: &'static str,
        at: usize,
        to: &'static str,
        to_at: usize,
    },
    DeletePage(&'static str),
    /// Holon moves the first page below the second one, as its last child.
    Under(&'static str, &'static str),
    /// A new page with this title and one line.
    NewPage(&'static str),
    /// The same, but first below line `at` of this page.
    NewPageBelow(&'static str, &'static str, usize),
    /// In Holon the page becomes a line of the second page, behind its line
    /// `at`.
    ToLine(&'static str, &'static str, usize),
    /// In Holon this line, or line `at` of this page, becomes a page.
    ToPage(&'static str, usize),
    /// Holon makes a new page of this line, or of line `at` of this page: the
    /// lines below it go there and it stays as a link. That is several changes
    /// of the store, with so many calls and events between two of them.
    TurnToPage(&'static str, usize, usize),
    /// A person takes the last [`Step::TurnToPage`] back, with so many calls
    /// and events between two changes.
    UndoTurn(usize),
    /// A person gives the file another title.
    Title(&'static str, &'static str),
    /// The last file that a person took away stands at its path again, as it
    /// was: first one of those whose pages stay since all files went.
    BringBack,
    /// Six files of six pages come at one moment, or go again.
    Checkout(bool),
    /// A person gives a page a new title in Holon.
    Name(&'static str, &'static str),
    /// The judge of a rename: this page has one file, with this name. In org
    /// this is its title too; an outline has its title in the text. For p1 a
    /// title, for p2 a path without its ending.
    Called(&'static str, &'static str),
    /// So many neighbours of one parent, from line `at` on, go to another place
    /// under this parent: in a file, or in Holon.
    ShiftIn(&'static str, Shift),
    ShiftHolon(&'static str, Shift),
    /// A program that still has the file open that came off a page last saves it
    /// without line `at`.
    SaveLate(usize),
    /// Holon hears nothing of what was done to the files until now.
    Lose,
    /// So many calls and events, in the order of the case.
    Go(usize),
    Wait(u64),
    /// The next call does its work, and its end never comes.
    Hang,
    /// Time passes until the next call is a change of the store by a job.
    ToLanding,
    /// This change is made, and its end never comes.
    HangLanding,
    /// The end of the change or the read that hung comes: a good one, or an
    /// error of the change.
    HangEnds(bool),
    /// Time passes until Holon removes a slot. This call does nothing until
    /// [`Step::RemovalEnds`].
    HoldRemoval,
    /// Time passes until a job changed the store. Its look at the store after
    /// that does nothing until [`Step::RemovalEnds`].
    HoldLanded,
    /// The held call does its work, and its end comes.
    RemovalEnds,
    /// An editor saves the text of the first slot into this file.
    OldText(&'static str),
    /// The disk has no rename that never replaces a file.
    NoSwap,
    /// The next call of this kind ends so.
    Fails(Kind, Fault),
    /// The process ends, and the store on the disk is so many saves older.
    Crash(usize),
    /// The process ends, and the records on the disk are so many commits older.
    CrashOldRecords(usize),
    /// Time passes until Holon ended the record of this page and it has no file
    /// yet; then the process ends. Does nothing when this never comes.
    CrashWithoutFile(&'static str),
    /// The judge of a hidden value: the page has the one that it began with.
    Hidden(&'static str),
    /// Time passes until all is done, and the judge looks.
    Rest,
    /// A person changes to the other branch of git: at one moment files come, go
    /// and get other texts. The first other branch is the vault at the start.
    Switch,
    /// The folder of the vault is there, or it is not.
    Vault(bool),
    /// A new page of Holon with this title and no line.
    EmptyPage(&'static str),
    /// See [`Files::same_word`].
    SameWord(&'static str, usize, bool),
    /// The judge of values without a word: each stands in a line or a copy.
    AllStand(&'static [&'static str]),
    /// The judge: Holon made no kept copy.
    NoCopy,
    /// A program opens this file and keeps the text that it shows.
    Open(&'static str),
    /// The program changes line `at` of the text that it has, and saves all of
    /// this text to the path that it knows.
    SaveOpen(Op, usize),
    Types(Typing),
    /// All spellings of a name are one file from now on, as on a Mac.
    Folds,
    /// A person adds so many lines at the end of a file.
    AddMany(&'static str, usize),
    /// A person gives a page a new title in the text of its file. Does nothing
    /// in org: there the name of the file is the title.
    FileTitle(&'static str, &'static str),
    /// The user answers question `at` of those that stand. `late`: the newest
    /// question that Holon ever asked, also when it stands no more.
    Answer {
        at: usize,
        accept: bool,
        late: bool,
    },
    /// The disk refuses each change at this path, or takes them again. The path
    /// "" is the folder of the vault: no file comes, goes or changes there.
    ReadOnly(&'static str, bool),
    /// The user takes back the last removal that an answer made.
    UndoRemoval,
    /// The user gives line `at` of a page a text that the format cannot write.
    BadText(&'static str, usize),
    /// A program saves the first file under the second name, with a change of
    /// line `at`, and the first file goes.
    SaveAs {
        from: &'static str,
        to: &'static str,
        op: Op,
        at: usize,
        between: NameGap,
    },
    /// Time passes until Holon read the file of the last [`Step::SaveAs`], and
    /// then `go` calls and events. Then the program saves this file again.
    SaveAgain {
        words: Again,
        go: usize,
    },
}

/// A person types word after word into one line of a page, and one other
/// change comes in the middle of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Typing {
    pub page: &'static str,
    pub at: usize,
    /// In the file, else in Holon.
    pub in_file: bool,
    /// So many calls and events between the two words of each half second.
    pub go: usize,
    pub beside: Beside,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beside {
    /// A person deletes this one of the files of the other pages.
    FileGoes(usize),
    /// The other side changes this line of the same page.
    Change(Op, usize),
}

/// The half seconds of one [`Typing`].
const TYPED_TURNS: usize = 16;
/// So many of them before the other change.
const TURNS_BEFORE: usize = 4;
/// A page whose file went leaves the store after so many listings.
const LISTINGS_OF_A_DELETION: usize = 3;
/// Without the words the other change lands in this time.
const LANDS_ALONE: Duration = Duration::from_secs(60);
const OPEN_LEFT: &str = "an old window saves to the path that its page left";
const OPEN_BRINGS: &str = "an old window brings a line back that is on another page";
const OPEN_OLDER: &str = "an old window saves over a newer text of its page";
const OPEN_ALONE: &str = "an old window saves its page, which has no file";
const OPEN_OVER: &str = "an old window saves over the file of another page";

const ANSWERED: &str = "an answer to a question that stands";
const ANSWERED_LATE: &str = "an answer to a question that stands no more";
const ANSWER_REMOVES: &str = "an answer took the lines of a page away";
const ANSWER_LEAVES: &str =
    "an answer took lines of a page away and left one that Holon had changed";
const ANSWER_KEEPS: &str = "an answer took a page away, and a kept copy has its words";
const ANSWER_WRITES: &str = "an answer brought the lines of an emptied file back";
const COPY_OF_A_LINE: &str = "an edited copy of a page that is a line now is its old file";
const OVER_AN_OLD_COPY: &str = "Holon moved a page to the path of a copy that it had taken off";
const INTO_REFUSED: &str = "a line went into a refused second file";
const REFUSED_ENDS: &str = "a second file with a line that went there is alone again";
const READ_THEN_CHANGED: &str = "a page changed after Holon read it and before its question came";
const REMOVAL_UNDONE: &str = "a removal that an answer made was taken back";
const REFUSES_A_CHANGE: &str = "a path that is read-only refused a change";

/// What stands on the disk during so many calls and events of a save under a
/// new name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameGap {
    None,
    NoFile(usize),
    BothFiles(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Again {
    /// One more new text for the line of the first save.
    Newer,
    /// Each line has the words of the last sync before the new name.
    FromBefore,
}

/// Holon read the new text of a page at a new path, and a person saves the
/// file again.
const NEWER_AGAIN: &str = "a file with a new name and a new text gets a newer text";
const BEFORE_AGAIN: &str = "a file with a new name and a new text gets the text from before";
/// The same without [`Step::SaveAs`].
const NEWER_BY_HAND: &str = "a file that was renamed and edited gets a newer text";
const BEFORE_BY_HAND: &str = "a file that was renamed and edited gets the text from before";

fn marks(block: &EntityUri, value: Option<Value>) -> BlockWrite {
    BlockWrite::SetField {
        block: block.clone(),
        field: BlockWriteField::Marks,
        value,
    }
}

#[derive(Debug, Clone)]
enum Part {
    Write(BlockWrite),
    /// Holon refuses this when a line or a page stands below it.
    DeleteLeaf(EntityUri),
}

/// The changes that an operation of Holon still has to make.
#[derive(Debug)]
struct Parts {
    next: VecDeque<Part>,
    between: usize,
    wait: usize,
    /// What can be taken back after the last one.
    makes: Option<Turned>,
}

#[derive(Debug, Clone)]
struct Turned {
    line: EntityUri,
    page: EntityUri,
    text: String,
    link: Option<Value>,
    /// Where the lines stood that went to the page, in their order.
    were: Vec<(EntityUri, Place)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockKind {
    /// A source block with two lines of text.
    Source,
    /// The same, with the id that its place gives it: its file shows no id.
    SourceOfItsPlace,
    Image,
}

/// Line `at` with the block directly below it goes to the end of another file,
/// where the block stands below another headline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PastedBlock {
    pub from: &'static str,
    pub at: usize,
    pub to: &'static str,
    /// Below a new headline, else below the last line of the file.
    pub below_new: bool,
    /// The pasted block has one word more.
    pub edited: bool,
    pub how: PasteHow,
    /// So many calls and events between the two saves of a cut and a paste.
    pub between: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteHow {
    Copy,
    CutFirst,
    PasteFirst,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shift {
    pub at: usize,
    pub count: usize,
    /// So many of the other lines of the parent stand before them.
    pub to: usize,
}

/// A line goes by cut or copy, and paste, to another file or to another place
/// of its own one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Carried {
    pub from: &'static str,
    pub at: usize,
    pub to: &'static str,
    /// It stands behind this line.
    pub to_at: usize,
    pub what: CarryWhat,
    /// The file with the pasted line is saved first. In one file: there is one
    /// save, and it has both.
    pub paste_first: bool,
    /// So many calls and events between the two saves.
    pub between: usize,
    /// Holon gets one word more for the first carried line.
    pub typed: Option<Typed>,
}

/// So many calls and events after the word, or after the saves before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Typed {
    BeforeTheSaves(usize),
    BetweenTheSaves(usize),
    AfterTheSaves(usize),
    /// Before the saves, into the last carried line. With `stop` the process
    /// ends between the saves, and the store on the disk is so many saves
    /// older.
    IntoTheLast { go: usize, stop: Option<usize> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CarryWhat {
    CutAlone,
    CutWithAllBelow,
    /// The same, but the last child stands beside the line after the paste.
    CutLastChildBeside,
    Copy,
}

const GONE_IN_A_WRITE: &str =
    "a file went while Holon wrote its page, and a folder is closed";
const OLD_FILE_BACK: &str = "OLDFILEBACK1987";
/// The page is deleted, and its record names another path or none.
const BACK_AT_ANOTHER_NAME: &str = "OLDFILEBACK1987 at a name that no record of the page has";
const TO_A_FREE_PATH: &str =
    "a page that Holon deleted lives at the free path that its file got (RENAMEDTOFREEPATH1987)";
fn came_without_a_reason(notice: &Notice) -> String {
    format!("came without a reason: {notice:?}")
}

const REPLACED_IN_COPY: &str = "a word that Holon replaced stays away from the last copy";
const BACK_IN_THE_REMOVAL: &str =
    "a file with the text of the last sync came back while Holon removed the file of its page";
const EDITED_BACK_IN_THE_REMOVAL: &str =
    "a file came back with a changed word while Holon removed the file of its page";
const DELETED_UNREAD: &str =
    "a person deleted the file of a deleted page before Holon read its new text";
const UNREAD_WENT: &str = "a person deleted a file before Holon read its new word";
const BACK_AFTER_STOP: &str =
    "the file of a deleted page came back, and no saved record says that its path was free";
const NEW_TEXT_WENT: &str =
    "a removal took a text off that Holon had not read, while another file hangs";
/// Holon wrote the undone text into the file, and the person puts this file
/// back: it brings nothing back that the person had replaced before.
pub const UNDONE_IN_A_FILE_BACK: &str = "a file is back with a text that only an undo put into it";
/// COPYOFDELETED1987.
pub const COPY_IS_THE_FILE: &str =
    "a copy that Holon has as the file of its page goes with the page";
pub const COPY_OF_DELETED: &str = "a copy of the unchanged file of a deleted page goes with it";
const LOST_ITS_ID: &str =
    "a text that lost its id stays the file of its page beside a refused copy";
const BEFORE_THE_END: &str = "a new text came before the end of the job of the copy";
const THEN_ITS_PAGE: &str = "a new text before the end of the job of the copy is the page";
const THEN_A_NEW_ONE: &str = "a new text before the end of the job of the copy is a new page";

/// A new text without an id at the path of a page, beside a copy that has the
/// id. The lines are those of the moment when it came.
struct LostId {
    page: String,
    /// The last text at the path.
    had: Vec<Line>,
    in_store: Vec<Line>,
    new: Vec<Line>,
}

type Running = (EffectId, Pin<Box<dyn Future<Output = Ended> + 'static>>);

/// UNDOLINE1987: for the core nothing changed.
pub const UNDONE_UNSEEN: &str =
    "an undo that came before a job saw the deletion leaves what the person did in the file";
const UNDONE_AFTER_A_LOOK: &str = "an undo after a job saw the deletion";

const TYPED_BESIDE_A_NEW_PAGE: &str = "Holon typed in a carry after it made a page of a new file";

pub struct Files {
    ports: Ports<'static>,
    hub: Hub,
    disk: SimDisk,
    store: SimStore,
    records: SimRecords,
    core: Option<FileSync>,
    running: Vec<Running>,
    touched: Vec<FileKey>,
    /// The new paths of the renames between their two steps, see
    /// [`Step::NoSwap`]. No person sees such a file yet.
    twice: BTreeMap<u64, String>,
    /// The removal of a slot that [`Step::HoldRemoval`] holds.
    held: Option<u64>,
    /// The change or the read that hangs, and its good end.
    hung_call: Option<(u64, Reply)>,
    /// The slots whose end the records have.
    ended_slots: BTreeSet<SlotName>,
    /// Since the last rest.
    messages_lost: bool,
    told: Vec<Told>,
    now: Now,
    starts: u64,
    /// The pages that a person made in Holon.
    pages: usize,
    /// When each job began.
    jobs: Vec<(Duration, String)>,
    /// Since the last rest.
    way: judge::WayToRest,
    ledger: Ledger,
    /// See [`Seen::met`].
    met_texts: Vec<(Op, String)>,
    /// See [`Seen::deleted_in_holon`].
    deleted_in_holon: BTreeSet<String>,
    /// See [`Seen::went_with_a_deleted_file`].
    went_with_a_deleted_file: BTreeSet<String>,
    parts: Option<Parts>,
    turned: Option<Turned>,
    /// The parent that a person of Holon gave a page, and all above it.
    under: BTreeMap<EntityUri, Vec<EntityUri>>,
    excused: Excused,
    /// The title of a page after a crash took its new one away.
    names_lost: BTreeMap<String, String>,
    /// The text that Holon last read or wrote at each path.
    known: BTreeMap<String, String>,
    /// `known` at the last rest: a file that went is not in `known`.
    known_at_rest: BTreeMap<String, String>,
    known_stamps: BTreeMap<String, Stamp>,
    known_of_page: BTreeMap<String, String>,
    /// The text of each copy when a person made it, by its inode.
    copied: BTreeMap<u64, String>,
    /// The path where Holon last read each page.
    read_at: BTreeMap<String, String>,
    /// The pages that Holon read last at a new path with a new text, with the
    /// text that it knew before.
    new_names: BTreeMap<String, String>,
    /// The page of the last [`Step::SaveAs`], the text that Holon knew before
    /// it, and the line.
    saved_as: Option<(String, String, usize)>,
    /// The last write of Holon to each page: its time, and the text that it took off.
    last_write: BTreeMap<String, (i128, String)>,
    /// The new line of that save, when it added one.
    added_by_save_as: Option<String>,
    /// The page id and the words of each new file that a person took away after
    /// Holon read it: Holon can still make a page of it (READISKEPT1987).
    read_and_gone: Vec<(Option<String>, BTreeSet<String>)>,
    /// The words that the store ever had, of each page.
    ever_stored: BTreeMap<String, BTreeSet<String>>,
    /// The lines of each page when the user deleted it in Holon.
    deleted: BTreeMap<String, Vec<Line>>,
    /// The lines that the user deleted in Holon and that no job looked for
    /// since, each with its page.
    unseen_deletions: BTreeMap<EntityUri, EntityUri>,
    /// The lines that went with each line that the user deleted in Holon and
    /// did not bring back.
    user_deletions: BTreeMap<EntityUri, Vec<StoredBlock>>,
    /// The kept copies of a file that Holon wrote over for a page that lived.
    off_a_live_page: BTreeSet<String>,
    /// The conflict files that a listing of this process showed.
    listed_conflicts: BTreeSet<String>,
    /// The take-ins that run and began after a person put their file back.
    take_ins: BTreeMap<EffectId, FileKey>,
    /// The jobs that write a page out or remove its file, until they end.
    writes_out: BTreeMap<EffectId, String>,
    /// OLDFILEBACK1987: a file came back with the text of the last sync while
    /// this job of its deleted page ran. Without a job, and Holon did not read
    /// that the file went: the removal of the page
    /// was open in the saved record, and it names no file at this path.
    back_in_job: BTreeMap<String, (Option<EffectId>, String, String)>,
    /// Holon read that no file is here since a person took the last one away.
    read_as_free: BTreeSet<String>,
    /// The deleted pages whose unchanged file got a name that Holon read as free.
    to_a_free_path: BTreeSet<String>,
    /// See [`Seen::at_a_free_path`].
    at_a_free_path: BTreeSet<String>,
    /// See [`Seen::went_unseen`].
    went_unseen: BTreeMap<&'static str, BTreeSet<String>>,
    /// See [`Seen::edited_unread`].
    edited_unread: BTreeSet<String>,
    /// OLDFILEBACK1987: no saved record said at the last stop that the paths of
    /// these files of deleted pages were free, and no read said it since.
    free_not_saved: BTreeSet<String>,
    /// The pages that a notice told as alive since Holon deleted them.
    told_alive: BTreeSet<String>,
    /// The page files that a person took away, with their texts.
    lost: Vec<(String, String)>,
    /// The new names of files that Holon did not read there yet, with the page.
    unseen_names: BTreeSet<(String, String)>,
    /// The files of the branch that [`Step::Switch`] brings.
    other_branch: BTreeMap<String, String>,
    /// The path and the text that a program has, see [`Step::Open`].
    window: Option<(String, String)>,
    listings: usize,
    /// The words that went with the last [`Step::Switch`].
    only_in_the_other_branch: BTreeSet<String>,
    /// All words that a read of a file ended with.
    read_words: BTreeSet<String>,
    /// The paths of `lost` where a copy of a page file stood last.
    lost_copies: BTreeSet<String>,
    /// The pages that had a file at the last rest beside a known file, each with
    /// its path.
    known_pages: BTreeMap<String, String>,
    /// The living pages whose files are away since no known file was left, each
    /// with the path of its file.
    all_went: BTreeMap<String, String>,
    /// The paths of them since the last rest, and their pages in the whole case.
    went_lately: BTreeSet<String>,
    ever_went: BTreeSet<String>,
    /// The paths of the file of each page since the last rest. Holon knows the
    /// one that it read last.
    paths_of: BTreeMap<String, BTreeSet<String>>,
    /// The pages whose file went while another known file was there.
    went_first: BTreeSet<String>,
    /// Those of `all_went` with a file of another page at their path.
    taken_over: BTreeSet<String>,
    /// Those of `all_went` that a listing did not find, with no known file
    /// beside them, and those whose next save of the records landed.
    listed_went: BTreeSet<String>,
    saved_went: BTreeSet<String>,
    /// No known file is there now.
    none_left: bool,
    /// The number of the file that a person took away last.
    freed: Option<u64>,
    /// The files on a disk that is away.
    away: Vec<(String, Shown)>,
    /// Holon saw no file there and read none there since.
    seen_empty: BTreeSet<String>,
    /// The last texts of the page files at the paths that they left: by a
    /// deletion, or by a rename over their own copy.
    left_paths: Vec<(String, String)>,
    /// The copies that this process read, each with its page.
    read_copies: BTreeMap<String, String>,
    /// Those of them whose job ended after a read of the file of the page.
    refused_copies: BTreeMap<String, String>,
    /// The take-ins that run.
    looks: BTreeMap<EffectId, String>,
    /// The job of each call.
    job_of_call: BTreeMap<u64, EffectId>,
    /// The new texts that can be the file of the page or a new page.
    either: BTreeMap<String, LostId>,
    /// The paths where Holon last read that no file is there.
    gone_seen: BTreeSet<String>,
    /// The files with an open write at the last stop whose old text was in the
    /// slot, with the inode of it.
    exchanged_at_stop: BTreeMap<String, u64>,
    /// The pages that a job of Holon took out of the store, also when they
    /// live again.
    let_go: BTreeSet<String>,
    /// The store never takes a change with this word.
    never_takes: Option<String>,
    left_a_line: BTreeSet<String>,
    /// See [`Seen::acts`].
    acts: Vec<String>,
    /// See [`Seen::paths_given`].
    paths_given: BTreeMap<String, BTreeSet<String>>,
    /// See [`Seen::first_at`].
    first_at: BTreeMap<String, String>,
    /// Since both sides last were the same and nothing waited: the pages whose
    /// file got a new name, with the folders of both names, and the pages that
    /// Holon made, with the page above each.
    renamed_files: Vec<(String, [String; 2])>,
    new_pages: Vec<(String, String)>,
    /// See [`Seen::made_in_a_rename`].
    made_in_a_rename: BTreeMap<String, BTreeSet<String>>,
    /// The notices that stand, and those that came without a reason.
    stands: Vec<Notice>,
    /// Each question with its page and the lines that the page had then.
    asked: Vec<(Question, String, Vec<Line>)>,
    /// The pages whose removal the user accepted, with the lines that the
    /// question was about.
    accepted: BTreeMap<String, Vec<Line>>,
    /// Each page as the core read it last.
    core_read: BTreeMap<String, Vec<Line>>,
    /// The page of the last removal, as it was before.
    removed: Vec<StoredBlock>,
    /// The emptied files that the user wants back, with their page.
    wanted_back: BTreeMap<String, String>,
    /// The refused second files that a line went into.
    into_refused: BTreeSet<String>,
    without_reason: Broken,
    /// The reds that wait for a card of the core.
    pub waits: BTreeMap<&'static str, String>,
    /// Which of the things that can come next comes: used round and round.
    order: Vec<usize>,
    picks: usize,
    pub trace: Vec<String>,
    /// Starts of each job over the same records, since the last news.
    same_starts: BTreeMap<(String, String), usize>,
    /// The steps that did something.
    pub done: BTreeMap<String, u64>,
    /// See [`orders`].
    orders: orders::Before,
}

fn path(name: &str) -> FileKey {
    FileKey::parse(name).expect("a path of the world")
}

/// The text of the file with other lines.
fn text_with(old: &str, outline: &Outline) -> String {
    if is_org() {
        write_org_over(old, outline).expect("a file that the test can read")
    } else {
        write_outline(outline)
    }
}

fn page_in(text: &str) -> Option<String> {
    read_outline(text).ok()?.page
}

/// The text of a line with one word more: in the name of an image, else at the
/// end.
fn with_word(text: &str, word: &str) -> String {
    match text.strip_suffix(".png]]") {
        Some(name) => format!("{name}-{word}.png]]"),
        None => fields::with_title(text, |title| with_more(title, word)),
    }
}

fn plain_line(depth: usize, text: String) -> OutlineLine {
    OutlineLine {
        depth,
        text,
        shown: None,
        id: None,
        outside: BTreeMap::new(),
    }
}

fn view_lines(lines: &[OutlineLine]) -> Vec<Line> {
    let line = |l: &OutlineLine| Line {
        id: l.id.clone(),
        depth: l.depth,
        text: fields::text_and_property(&l.text, l.shown.as_deref()),
    };
    lines.iter().map(line).collect()
}

fn below(lines: &[OutlineLine], at: usize) -> std::ops::Range<usize> {
    let more = lines[at + 1..]
        .iter()
        .take_while(|l| l.depth > lines[at].depth);
    at + 1..at + 1 + more.count()
}

pub const OLDER_COPY_LEFT: &str = "only a copy from before the last sync is left";

/// The lines of one parent in their new order, and which of them move.
struct Shifted {
    old: Vec<usize>,
    new: Vec<usize>,
    moves: Vec<usize>,
}

/// `None`: no two lines have one parent.
fn shifted(depths: &[usize], shift: Shift) -> Option<Shifted> {
    let len = depths.len();
    (0..len).find_map(|more| shifted_at(depths, (shift.at + more) % len, shift))
}

fn shifted_at(depths: &[usize], at: usize, shift: Shift) -> Option<Shifted> {
    let depth = depths[at];
    let same = |n: &usize| depths[*n] == depth;
    let above = (0..at).rev().take_while(|n| depths[*n] >= depth);
    let below = (at..depths.len()).take_while(|n| depths[*n] >= depth);
    let mut old: Vec<usize> = above.chain(below).filter(same).collect();
    old.sort();
    let count = shift.count.min(old.len() - 1);
    let from = old.iter().position(|n| *n == at).unwrap();
    let moves: Vec<usize> = old[from..].iter().take(count).copied().collect();
    let stay: Vec<usize> = old.iter().copied().filter(|n| !moves.contains(n)).collect();
    let end = |to: usize| {
        let mut new = stay.clone();
        let to = to % (stay.len() + 1);
        new.splice(to..to, moves.iter().copied());
        new
    };
    let new = [shift.to, shift.to + 1]
        .map(end)
        .into_iter()
        .find(|new| *new != old);
    new.filter(|_| count > 0)
        .map(|new| Shifted { old, new, moves })
}

/// The first line that `lines` begins with: by its id, else by its text.
fn find(lines: &[OutlineLine], wanted: &OutlineLine) -> Option<usize> {
    let same = |l: &OutlineLine| match &wanted.id {
        Some(id) => l.id.as_ref() == Some(id),
        None => l.text == wanted.text,
    };
    lines.iter().position(same)
}

fn hidden_field() -> BlockWriteField {
    BlockWriteField::parse(hidden()).expect("a plain property key")
}

/// The value of each line that no file shows.
fn hidden_of(state: &StoreState) -> impl Iterator<Item = (String, String)> {
    state
        .blocks
        .values()
        .filter_map(|block| match block.properties.get(hidden()) {
            Some(Value::String(value)) => Some((block.id.id().into(), value.clone())),
            _ => None,
        })
}

fn take_out(outline: &mut Outline, carried: &[OutlineLine]) {
    for line in carried {
        let Some(at) = find(&outline.lines, line) else {
            continue;
        };
        for more in below(&outline.lines, at) {
            outline.lines[more].depth -= 1;
        }
        outline.lines.remove(at);
    }
    blocks_below_headlines(&mut outline.lines);
}

/// A source block and an image of an org file belong to the headline before
/// them, wherever a person puts them.
fn blocks_below_headlines(lines: &mut [OutlineLine]) {
    if !is_org()
        || planted_faults::fault!(
            "holon-file-sync::world-a-pasted-block-keeps-the-depth-of-a-headline",
            false,
            true
        )
    {
        return;
    }
    let mut depth = 0;
    for line in lines {
        match is_block_text(&line.text) {
            true => line.depth = depth,
            false => depth = line.depth + 1,
        }
    }
}

/// The lines stand behind the line `behind` and all below it, else at the end.
fn put_in(outline: &mut Outline, behind: Option<&OutlineLine>, carried: &[OutlineLine]) {
    let lines = &mut outline.lines;
    let at = behind.and_then(|line| find(lines, line));
    let (to, depth) = at.map_or((lines.len(), 0), |at| {
        (below(lines, at).end, lines[at].depth)
    });
    let top = (carried.iter().map(|l| l.depth).min()).expect("a line is carried");
    let moved = carried.iter().map(|l| OutlineLine {
        depth: l.depth - top + depth,
        ..l.clone()
    });
    lines.splice(to..to, moved);
    blocks_below_headlines(lines);
}

fn view_of(state: &StoreState) -> View {
    let lines = |page: &EntityUri| {
        let mut depths = BTreeMap::from([(page.clone(), 0)]);
        let below = state.subtree(page).into_iter().skip(1);
        below
            .map(|b| {
                let depth = depths[&b.block.parent_id];
                depths.insert(b.block.id.clone(), depth + 1);
                Line {
                    id: shows_id(&b.block).then(|| b.block.id.id().to_string()),
                    depth,
                    text: fields::text_and_property(
                        &shown_text(&b.block),
                        (b.block.properties.get(SHOWN))
                            .and_then(shown_part)
                            .as_deref(),
                    ),
                }
            })
            .collect()
    };
    let pages = state.pages();
    pages
        .iter()
        .map(|p| (p.id().to_string(), lines(p)))
        .collect()
}

impl Files {
    /// Two pages with their files, each with three lines, the second one below
    /// the first one: l1 to l3 in a.outline, l4 to l6 in b.outline.
    pub fn new(org: bool, order: &[usize]) -> Self {
        use_org(org);
        let hub = Hub::default();
        let sim: &'static SimPorts = Box::leak(Box::new(SimPorts { hub: hub.clone() }));
        let ports = Ports {
            files: sim,
            store: sim,
            records: sim,
            follow: sim,
            format: format(),
            merge: &WordMerge,
        };
        let mut files = Files {
            ports,
            hub,
            disk: SimDisk::default(),
            store: SimStore::default(),
            records: SimRecords::default(),
            core: None,
            running: Vec::new(),
            touched: Vec::new(),
            orders: orders::Before::default(),
            twice: BTreeMap::new(),
            held: None,
            hung_call: None,
            ended_slots: BTreeSet::new(),
            messages_lost: false,
            told: Vec::new(),
            now: Now {
                awake: Duration::ZERO,
                wall: WallTime(1_800_000_000_000),
            },
            starts: 0,
            pages: 0,
            jobs: Vec::new(),
            way: judge::WayToRest::default(),
            ledger: Ledger::default(),
            met_texts: Vec::new(),
            deleted_in_holon: BTreeSet::new(),
            went_with_a_deleted_file: BTreeSet::new(),
            parts: None,
            turned: None,
            under: BTreeMap::new(),
            excused: Excused::new(),
            names_lost: BTreeMap::new(),
            known: BTreeMap::new(),
            known_at_rest: BTreeMap::new(),
            known_stamps: BTreeMap::new(),
            known_of_page: BTreeMap::new(),
            copied: BTreeMap::new(),
            read_at: BTreeMap::new(),
            new_names: BTreeMap::new(),
            saved_as: None,
            last_write: BTreeMap::new(),
            added_by_save_as: None,
            read_and_gone: Vec::new(),
            ever_stored: BTreeMap::new(),
            deleted: BTreeMap::new(),
            unseen_deletions: BTreeMap::new(),
            user_deletions: BTreeMap::new(),
            off_a_live_page: BTreeSet::new(),
            listed_conflicts: BTreeSet::new(),
            take_ins: BTreeMap::new(),
            other_branch: BTreeMap::new(),
            writes_out: BTreeMap::new(),
            back_in_job: BTreeMap::new(),
            read_as_free: BTreeSet::new(),
            to_a_free_path: BTreeSet::new(),
            at_a_free_path: BTreeSet::new(),
            went_unseen: BTreeMap::new(),
            edited_unread: BTreeSet::new(),
            free_not_saved: BTreeSet::new(),
            told_alive: BTreeSet::new(),
            window: None,
            listings: 0,
            only_in_the_other_branch: BTreeSet::new(),
            read_words: BTreeSet::new(),
            lost: Vec::new(),
            unseen_names: BTreeSet::new(),
            lost_copies: BTreeSet::new(),
            known_pages: BTreeMap::new(),
            all_went: BTreeMap::new(),
            went_lately: BTreeSet::new(),
            ever_went: BTreeSet::new(),
            paths_of: BTreeMap::new(),
            went_first: BTreeSet::new(),
            taken_over: BTreeSet::new(),
            listed_went: BTreeSet::new(),
            saved_went: BTreeSet::new(),
            none_left: false,
            freed: None,
            away: Vec::new(),
            seen_empty: BTreeSet::new(),
            left_paths: Vec::new(),
            read_copies: BTreeMap::new(),
            refused_copies: BTreeMap::new(),
            looks: BTreeMap::new(),
            job_of_call: BTreeMap::new(),
            either: BTreeMap::new(),
            gone_seen: BTreeSet::new(),
            exchanged_at_stop: BTreeMap::new(),
            let_go: BTreeSet::new(),
            never_takes: None,
            left_a_line: BTreeSet::new(),
            acts: Vec::new(),
            paths_given: BTreeMap::new(),
            first_at: BTreeMap::new(),
            renamed_files: Vec::new(),
            new_pages: Vec::new(),
            made_in_a_rename: BTreeMap::new(),
            stands: Vec::new(),
            asked: Vec::new(),
            accepted: BTreeMap::new(),
            core_read: BTreeMap::new(),
            removed: Vec::new(),
            wanted_back: BTreeMap::new(),
            into_refused: BTreeSet::new(),
            without_reason: Broken::new(),
            waits: BTreeMap::new(),
            order: order.to_vec(),
            picks: 0,
            trace: Vec::new(),
            same_starts: BTreeMap::new(),
            done: BTreeMap::new(),
        };
        for title in ["a", "b"] {
            files.first_page(title);
        }
        files.store.saved = files.store.mem.clone();
        files.store.told.clear();
        files
            .ledger
            .did(Side::Holon, &View::new(), &files.store_view());
        let store = files.store_view();
        files.ledger.accept(&store);
        files.ledger.may_double.clear();
        files.other_branch = files.branch_now();
        files.ledger.typed_in_holon.clear();
        files
    }

    /// The next page, at this place, with a line of each depth. The first
    /// line of each depth 0 and the page have a value that no file shows.
    fn page_with(
        &mut self,
        title: &str,
        depths: &[usize],
        place: Place,
    ) -> (Vec<BlockWrite>, Outline) {
        self.pages += 1;
        let page = format!("p{}", self.pages);
        let id = EntityUri::block(&page);
        let secret = |block: &mut Block, ledger: &mut Ledger| {
            let value = format!("secret of {}", block.id.id());
            ledger.hidden.insert(block.id.id().into(), value.clone());
            block
                .properties
                .insert(hidden().into(), Value::String(value));
        };
        let create = |block: Block, after| BlockWrite::Create {
            block: Box::new(StoredBlock {
                place: Place {
                    parent: block.parent_id.clone(),
                    after,
                },
                block,
            }),
            moved_from: None,
        };
        let mut block = Block::new_text(id.clone(), place.parent, title);
        block.set_page(true);
        if is_org() {
            let title = Value::String(title.into());
            block.properties.insert("title".into(), title);
        }
        secret(&mut block, &mut self.ledger);
        let mut writes = vec![create(block, place.after)];
        let mut lines = Vec::new();
        let mut first = None;
        for &depth in depths {
            let word = self.ledger.new_word();
            let line = EntityUri::block(&word.replace('w', "l"));
            let (parent, after) = match (&first, depth) {
                (Some(first), 1) => (EntityUri::clone(first), None),
                (first, _) => (id.clone(), first.clone()),
            };
            let mut block = Block::new_text(line.clone(), parent, word.clone());
            if depth == 0 {
                secret(&mut block, &mut self.ledger);
            }
            writes.push(create(block, after));
            lines.push(OutlineLine {
                id: Some(line.id().to_string()),
                ..plain_line(depth, word)
            });
            first = first.or(Some(line));
        }
        let outline = Outline {
            page: Some(page),
            title: Some(title.into()),
            lines,
            ..Outline::default()
        };
        (writes, outline)
    }

    fn first_page(&mut self, title: &str) {
        let place = self.store.mem.last_place();
        let (writes, outline) = self.page_with(title, &[0, 1, 0], place);
        assert!(matches!(self.store.change(&[], &writes), Applied::Done(_)));
        let text = write_outline(&outline);
        self.disk.create(&format!("{title}.outline"), &text);
    }

    fn start(&mut self) {
        self.starts += 1;
        self.store.restart(self.starts);
        let slots = self.disk.slot_texts();
        let loaded = self.records.load(&slots).expect("the records load");
        let (core, effects) = FileSync::start(loaded, format(), self.now);
        self.core = Some(core);
        self.spawn(effects);
        self.tell(Event::Watching(true));
        let pages = self.store.mem.pages();
        self.tell(Event::FeedRestarted { pages });
    }

    /// The hidden values in the saved records.
    fn hidden_rows(&self) -> BTreeMap<String, String> {
        let value = |row: &Hidden| {
            let is = |(field, _): &&(BlockWriteField, _)| *field == hidden_field();
            let (_, value) = row.fields.iter().find(is)?;
            Some((row.line.id().into(), value.as_string()?.into()))
        };
        self.records.disk.hidden.iter().filter_map(value).collect()
    }

    /// A value is lost with the records only when a saved row had it, the loss
    /// took this row, and the saved store lacks it.
    fn lose_records(&mut self, commits: usize) -> Option<()> {
        let mut went = self.hidden_rows();
        if !self.records.lose(commits) {
            return None;
        }
        let files = self.files_view();
        (self.ledger).records_went_back(&view_of(&self.store.saved), &files);
        let still: BTreeMap<_, _> = hidden_of(&self.store.saved)
            .chain(self.hidden_rows())
            .collect();
        went.retain(|id, value| still.get(id) != Some(value));
        let mut had = self.ledger.hidden.clone();
        had.retain(|id, value| went.get(id) != Some(value));
        let lost = self.ledger.hidden_lost(&had, &self.files_view());
        *(self.excused.entry(HIDDEN_LOST_WITH_RECORDS)).or_default() += lost;
        self.crash(0);
        Some(())
    }

    /// The end of a removal at a free path is saved without a row of its slot.
    fn free_paths_at_stop(&mut self) {
        let store = self.store_view();
        self.free_not_saved.clear();
        for row in &self.records.disk.files {
            let name = row.file.as_str();
            let saved_free = row.open_write.as_ref().is_some_and(|open| {
                let has_row = self.records.disk.slots.iter().any(|s| s.name == open.slot);
                matches!(open.change, FileChange::Remove { .. }) && !has_row
            });
            if let Base::Known { text, .. } = &row.base
                && !saved_free
                && self.disk.text(name).is_none()
                && !store.contains_key(row.page.as_str())
            {
                self.known.insert(name.into(), text.to_string());
                self.free_not_saved.insert(name.into());
            }
        }
    }

    /// The files whose old text an open write took off into its slot.
    fn exchanged(&self) -> BTreeMap<String, u64> {
        let rows = self.records.disk.files.iter();
        rows.filter_map(|row| {
            let open = row.open_write.as_ref()?;
            let FileChange::Exchange { expect, .. } = &open.change else {
                return None;
            };
            let old = expect.stamp.inode;
            (self.disk.names.get(&open.slot.0) == Some(&old))
                .then(|| (row.page.id().to_string(), old))
        })
        .collect()
    }

    /// The file of the page went, and an exchange from before the last stop is
    /// still open.
    fn gone_after_exchange(&mut self, page: &str) {
        if let Some(old) = self.exchanged_at_stop.get(page)
            && self.exchanged().get(page) == Some(old)
            && !self.has_a_file(page)
        {
            self.ledger.gone_after_exchange.insert(page.into());
        }
    }

    fn crash(&mut self, steps_back: usize) {
        self.accepted.clear();
        self.wanted_back.clear();
        let mem = self.store_view();
        self.listed_went.clone_from(&self.saved_went);
        self.running.clear();
        self.held = None;
        self.hung_call = None;
        self.parts = None;
        assert!(self.hub.is_empty(), "a port call outlived its future");
        self.disk.removals_stop();
        self.exchanged_at_stop = self.exchanged();
        for page in Vec::from_iter(self.exchanged_at_stop.keys().cloned()) {
            self.gone_after_exchange(&page);
        }
        // The stop came between the two steps of a rename.
        let before = self.files_view();
        for to in std::mem::take(&mut self.twice).into_values() {
            self.ledger.copies.insert(to.clone());
            self.ledger.were_copies.insert(to);
        }
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.core = None;
        self.user_deletions.clear();
        self.touched.clear();
        self.told.clear();
        self.store.told.clear();
        self.jobs.clear();
        self.same_starts.clear();
        self.now.awake = Duration::ZERO;
        self.stands.clear();
        self.ledger.no_notice_stands();
        self.listed_conflicts.clear();
        self.ledger.hung.clear();
        self.ledger.hung_reads.clear();
        self.ledger.hung_jobs.clear();
        self.ledger.hung_slots.clear();
        self.ledger.failed.clear();
        self.ledger.hung_listing = false;
        self.take_ins.clear();
        self.writes_out.clear();
        self.back_in_job.clear();
        self.looks.clear();
        self.read_copies.clear();
        // The next start knows only what a saved record says.
        let recorded = |name: &String| {
            let mut rows = self.records.disk.files.iter();
            rows.any(|row| row.file.as_str() == name)
        };
        self.refused_copies.retain(|copy, _| recorded(copy));
        self.gone_seen.retain(|name| !recorded(name));
        let pages = self.store.mem.pages();
        let titles = pages
            .iter()
            .map(|page| (page.id().to_string(), self.title(page.id())));
        let titles = Vec::from_iter(titles);
        let places: BTreeMap<_, _> = (self.store.mem.blocks.iter())
            .map(|(id, block)| (id.clone(), block.parent_id.clone()))
            .collect();
        let lost = self.store.saved.clone();
        let older = steps_back > 0 && !self.store.older.is_empty();
        self.store.go_back(steps_back);
        let mut rows = self.records.disk.files.iter();
        self.ledger.stopped_in_doubt |= rows.any(|row| row.being_taken_in.is_some());
        self.free_paths_at_stop();
        self.ledger.store_went_back(&view_of(&lost), &view_of(&self.store.saved));
        self.copies_of_pages_that_are_back();
        self.twins_after_a_stop();
        let marks = (self.records.disk.files.iter()).filter_map(|row| match row.being_taken_in {
            Some(TakenText::Known(hash)) => Some((row.page.id().to_string(), hash)),
            _ => None,
        });
        self.ledger.take_ins_stopped(&marks.collect());
        let saved = view_of(&self.store.saved);
        for row in &self.records.disk.files {
            if let (Some(TakenText::Known(hash)), Base::Known { text: base, .. }) =
                (row.being_taken_in, &row.base)
                && let Some(text) = (self.disk.text(row.file.as_str()))
                    .filter(|text| TextHash::of(text) == hash)
            {
                let [base, text] = [&**base, text].map(|text| {
                    let lines = read_outline(text).map_or(Vec::new(), |o| o.lines);
                    lines.into_iter().filter_map(|l| Some((l.id?, l.text))).collect()
                });
                let page = row.page.id().to_string();
                let edits = (self.ledger).stopped_before_a_take_in(
                    &page,
                    [&base, &text],
                    [&mem, &saved],
                );
                *self.excused.entry(EDIT_LOST).or_default() += edits;
            }
        }
        let [words, deletions, in_files] =
            (self.ledger).crash(&mem, &view_of(&self.store.saved), &self.files_view(), older);
        // The place of a page goes with the store that alone had the page.
        let saved = &self.store.saved.blocks;
        let given = self.under.len();
        self.under.retain(|page, _| {
            let is = saved.get(page).map(|b| &b.parent_id);
            !judge::place_went_with_the_store(places.get(page), is)
        });
        *self.excused.entry(judge::PLACE_LOST).or_default() += (given - self.under.len()) as u64;
        *self
            .excused
            .entry("only the lost store had it")
            .or_default() += words;
        let edits = (self.ledger)
            .edits_lost([&mem, &view_of(&self.store.saved)], &self.files_view());
        *self.excused.entry(EDIT_LOST).or_default() += edits;
        let again = (self.ledger)
            .lines_are_pages_again(&view_of(&self.store.saved), &self.files_view());
        *(self.excused.entry(LINE_LOST)).or_default() += again;
        let states = self.store.older.iter().chain([&self.store.saved]);
        let had: BTreeMap<_, _> = states
            .flat_map(hidden_of)
            .chain(self.hidden_rows())
            .collect();
        let hidden = self.ledger.hidden_lost(&had, &self.files_view());
        *(self.excused.entry(HIDDEN_LOST)).or_default() += hidden;
        *(self.excused.entry("only the lost store had its deletion")).or_default() += deletions;
        *(self.excused)
            .entry("only the lost store had its deletion in a file")
            .or_default() += in_files;
        self.start();
        self.ledger.holon_listened();
        for (page, had) in titles {
            let has = self.title(&page);
            if let Some(has) = has.as_ref().filter(|_| !self.ledger.went_back.is_empty()) {
                self.ledger.older_titles.insert(page.clone(), has.clone());
            }
            if has != had {
                let alone = |had: &String| self.only_the_store_had(&page, had);
                if let Some(has) = has.as_ref().filter(|_| had.as_ref().is_none_or(alone)) {
                    self.names_lost.insert(page.clone(), has.clone());
                }
                self.ledger.can_be_called(&page, has.into_iter().chain(had));
            }
        }
    }

    fn was_read(&mut self, name: &str, seen: &DiskSeen) {
        let text = match seen {
            DiskSeen::Text(shown) => &shown.text,
            DiskSeen::Gone(_) => {
                self.gone_seen.insert(name.into());
                self.read_copies.remove(name);
                self.refused_copies.remove(name);
                return;
            }
            _ => return,
        };
        self.gone_seen.remove(name);
        self.read_words.extend(word_list(text));
        if let Some(page) = page_in(text)
            && self.ledger.copies.contains(name)
        {
            self.read_copies.insert(name.into(), page);
        }
    }

    /// The take-in of a copy refused it when the last reads found its page in
    /// both files.
    fn take_in_ended(&mut self, name: &str) {
        if let Some(page) = self.page_if_whole(name) {
            self.ledger.file_was_read(&page);
        }
        let Some(page) = self.read_copies.get(name) else {
            return;
        };
        let has_it = |text: &String| page_in(text).as_ref() == Some(page);
        let in_copy = self.known.get(name).is_some_and(has_it);
        if in_copy && (self.known.iter()).any(|(file, text)| file != name && has_it(text)) {
            self.refused_copies.insert(name.into(), page.clone());
        }
    }

    /// The other files that Holon refused as copies of this page, with their lines.
    fn refused_texts(&self, page: &str, but: &str) -> BTreeMap<String, Vec<Line>> {
        (self.refused_copies.iter())
            .filter(|(copy, of)| *of == page && *copy != but && self.disk.text(copy).is_some())
            .filter_map(|(copy, _)| Some((copy.clone(), view_lines(&self.outline(copy)?.lines))))
            .collect()
    }

    /// LOSTTITLE1987: no file of the page and no saved record has this title.
    fn only_the_store_had(&self, page: &str, title: &str) -> bool {
        let shows = |path: &str, text: &str| {
            judge::stem(path) == title
                || read_outline(text).is_ok_and(|o| o.title.as_deref() == Some(title))
        };
        let in_a_file = (self.page_files().iter())
            .filter(|file| self.page_at(file).as_deref() == Some(page))
            .any(|file| shows(file, self.disk.text(file).unwrap()));
        let in_a_record = (self.records.disk.files.iter())
            .filter(|row| row.page.id() == page)
            .any(|row| {
                let text = match &row.base {
                    Base::Known { text, .. } => &**text,
                    Base::None | Base::NotKnown(_) => "",
                };
                row.old_title.as_deref() == Some(title) || shows(row.file.as_str(), text)
            });
        !in_a_file && !in_a_record
    }

    fn tell(&mut self, event: Event) {
        // The core can order its next moment for now.
        if !matches!(event, Event::Due) {
            self.same_starts.clear();
        }
        let mut line = format!("{:?} {event:?}", self.now.awake);
        line.truncate(line.floor_char_boundary(200));
        self.trace.push(line);
        let effects = self.core.as_mut().unwrap().step(event, self.now);
        self.look_at_notices();
        self.spawn(effects);
    }

    /// Each notice is judged when it comes: one that goes again before the rest
    /// can be false too.
    fn look_at_notices(&mut self) {
        let now = self.core.as_ref().unwrap().notices();
        self.notices_are(now);
    }

    fn notices_are(&mut self, now: Vec<Notice>) {
        self.ledger.notices_are(&now);
        // A page that is back leaves the notice of the pages that went.
        let shorter = |n: &Notice, old: &Notice| match (&n.what, &old.what) {
            (What::GoneAtStart { copies }, What::GoneAtStart { copies: old }) => {
                copies.iter().all(|at| old.contains(at))
            }
            _ => n == old,
        };
        let came = (now.iter()).filter(|n| !self.stands.iter().any(|old| shorter(n, old)));
        let came: Vec<Notice> = came.cloned().collect();
        if !came.is_empty() {
            self.adopt();
            self.count_all_went();
            let mut seen = self.seen();
            seen.notices.clone_from(&now);
            for notice in came {
                if let What::GoneAtStart { copies } = &notice.what {
                    let paths = copies.iter().map(|at| at.as_str().to_string());
                    self.ledger.gone_copies.extend(paths);
                }
                let mut ledger = self.ledger.since_the_last_rest();
                let rows = self.records.disk.slots.iter();
                let unread = rows.filter(|row| self.disk.unread_slots.contains(&row.name.0));
                for row in unread {
                    (ledger.unread_slots).insert(row.name.0.clone(), row.page.id().into());
                    ledger
                        .gone_beside_unreadable
                        .extend(self.page_in(&row.name.0));
                }
                let news = judge::news_in(&notice, &seen, &ledger);
                self.ledger.told(&news, &notice.about);
                self.trace.push(format!("  CAME {notice:?}"));
                if let (About::Line(line), What::Overruled(Overruled::Life)) =
                    (&notice.about, &notice.what)
                {
                    self.told_alive.insert(line.id().into());
                }
                let copy_text = match &notice.what {
                    What::KeptCopy { at, .. } => seen.kept.get(at.as_str()).map(|text| (at, text)),
                    _ => None,
                };
                let window_words = (copy_text.map(|(_, text)| ledger.window_words_in(text)))
                    .filter(|words| !words.is_empty());
                let what = format!("{:?}", notice.what);
                let ends: &[char] = match notice.what {
                    What::Refused(_) => &[' ', '{'],
                    _ => &[' ', '{', '('],
                };
                let name = what.split(ends).next().unwrap();
                *self.done.entry(format!("CAME {name}")).or_default() += 1;
                if judge::asks_about_a_file_that_is_back(&notice, &ledger) {
                    *(self.excused)
                        .entry("a question about a file that is back, until the look")
                        .or_default() += 1;
                    continue;
                }
                // The next look or listing ends it.
                let lately = |file: &FileKey| self.went_lately.contains(file.as_str());
                if judge::told_beside_a_file_that_came_off(&notice, &seen, &ledger) {
                    *(self.excused)
                        .entry("a notice about a page whose file Holon wrote over, with a copy")
                        .or_default() += 1;
                }
                if judge::tells_a_cut_of_lost_records(&notice, &ledger) {
                    *(self.excused.entry(judge::CUT_OF_LOST_RECORDS)).or_default() += 1;
                }
                if judge::beside_a_lost_id(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::BESIDE_A_LOST_ID)).or_default() += 1;
                }
                if judge::beside_a_placeholder(&notice, &seen) {
                    *(self.excused.entry(judge::BESIDE_A_PLACEHOLDER)).or_default() += 1;
                }
                if let About::File(file) = &notice.about
                    && judge::two_facts(file.as_str(), &seen)
                {
                    *(self.excused.entry(judge::TWO_FACTS)).or_default() += 1;
                }
                if judge::back_after_no_answer(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::WITHOUT_AN_ANSWER)).or_default() += 1;
                }
                if judge::read_before_it_went(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::READ_BEFORE_IT_WENT)).or_default() += 1;
                }
                if judge::told_before_the_event(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::BEFORE_THE_EVENT)).or_default() += 1;
                }
                if judge::went_after_the_read(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::WENT_AFTER_THE_READ)).or_default() += 1;
                }
                if judge::waits_for_a_path_that_got_free(&notice, &seen) {
                    *(self.excused.entry(judge::PATH_FREE_UNSEEN)).or_default() += 1;
                }
                if judge::beside_the_written_file(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::BESIDE_THE_WRITTEN_FILE)).or_default() += 1;
                }
                if judge::stood_before_the_page(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::STOOD_BEFORE_THE_PAGE)).or_default() += 1;
                }
                if judge::beside_the_twin_of_a_deleted_page(&notice, &ledger) {
                    *(self.excused.entry(judge::TWIN_OF_A_DELETED_PAGE)).or_default() += 1;
                }
                if judge::a_line_stays_with_a_new_word(&notice, &seen, &ledger) {
                    let what = "lines stay, one with a word that its file never showed";
                    *self.excused.entry(what).or_default() += 1;
                }
                if let What::KeptCopy { at, .. } = &notice.what
                    && let Some(text) = seen.kept.get(at.as_str())
                    && judge::kept_beside_an_older_file(text, &notice.about, &seen, &ledger)
                {
                    let what = "a kept copy has the last place of a word of a deleted file";
                    *self.excused.entry(what).or_default() += 1;
                }
                if let What::KeptCopy { at, .. } = &notice.what
                    && let Some(text) = seen.kept.get(at.as_str())
                    && judge::is_copy_of_a_page_without_a_file(text, &ledger)
                {
                    let what = judge::COPY_OF_A_PAGE_WITHOUT_A_FILE;
                    *self.excused.entry(what).or_default() += 1;
                }
                let without_a_word = !judge::can_come_for_a_time(&notice, &ledger)
                    && judge::cut_without_a_word_of_holon(&notice, &seen, &ledger);
                if without_a_word {
                    let what = judge::CUT_WITHOUT_A_WORD_OF_HOLON;
                    *self.excused.entry(what).or_default() += 1;
                }
                let fewer = judge::names_fewer_gone_pages(&notice, &self.stands);
                if fewer && !judge::has_a_reason(&notice, &seen, &ledger) {
                    let what = "fewer pages went at the start, and the next one comes back";
                    *self.excused.entry(what).or_default() += 1;
                }
                // The judge asks at the rest if such a word stands elsewhere too.
                let goes_again = without_a_word
                    || window_words.is_some()
                    || judge::copies_without(&notice, &ledger).is_some()
                    || fewer
                    || (judge::can_come_for_a_time(&notice, &ledger)
                        && (!matches!(notice.what, What::NoFile(WhyNoFile::Going { .. }))
                            || judge::something_holds_pages(&seen, &ledger)))
                    || judge::is_copy_of_older_records(&notice, &seen, &ledger)
                    || judge::is_slot_of_lost_records(&notice, &seen)
                    || judge::named_at_a_start(&notice, &ledger)
                    || judge::tells_of_an_undone_move(&notice, &ledger)
                    || judge::tells_of_a_move_that_an_older_store_undid(&notice, &seen, &ledger)
                    || matches!(&notice.what, What::GoneTogether { files, .. } if files.iter().all(lately));
                if !goes_again && !judge::has_a_reason(&notice, &seen, &ledger) {
                    self.without_reason
                        .push((judge::CAME, came_without_a_reason(&notice)));
                } else if !judge::read_both(&notice, &seen, &ledger) {
                    self.without_reason.push((
                        judge::CAME,
                        format!("came before both were read: {notice:?}"),
                    ));
                }
                if let Some((at, text)) = copy_text {
                    self.ledger.copy_was_made(at.as_str(), text);
                    if let Some(words) = window_words {
                        self.ledger.window_copies.insert(at.as_str().into(), words);
                    }
                }
            }
        }
        self.stands = now;
        self.remember_questions();
    }

    fn spawn(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            if let Work::SaveRecords(changes) = &effect.work {
                for change in changes {
                    let RecordChange::Record(r) = change else {
                        continue;
                    };
                    let (marks, waits) = (&r.lines, &r.waits);
                    let mut line = format!("    saves {:?} {marks:?} waits {waits:?}", r.file);
                    line.truncate(line.floor_char_boundary(700));
                    self.trace.push(line);
                }
            }
            if let Work::Job(job) = &effect.work {
                self.jobs.push((self.now.awake, format!("{job:?}")));
                let mut line = format!("  -> {job:?}");
                line.truncate(line.floor_char_boundary(120));
                self.trace.push(line);
                self.starts_with_news(job);
                if let Job::WriteOut(page) = job {
                    self.writes_out.insert(effect.id, page.id().into());
                }
                self.way.jobs += 1;
                if let Job::TakeIn(file) = job {
                    self.looks.insert(effect.id, file.as_str().into());
                }
                if let Job::TakeIn(file) = job
                    && self.ledger.back.values().any(|at| at == file.as_str())
                {
                    self.take_ins.insert(effect.id, file.clone());
                }
            }
            let id = effect.id;
            self.running
                .push((id, Box::pin(carry_out(effect, self.ports))));
        }
        let mut ended = Vec::new();
        self.running.retain_mut(|(id, future)| {
            let mut cx = Context::from_waker(Waker::noop());
            let end = future.as_mut().poll(&mut cx);
            for call in self.hub.open_ids() {
                self.job_of_call.entry(call).or_insert(*id);
            }
            match end {
                Poll::Ready(end) => {
                    ended.push((*id, end));
                    false
                }
                Poll::Pending => true,
            }
        });
        for (id, end) in ended {
            if let Some(file) = self.looks.remove(&id) {
                self.take_in_ended(&file);
            }
            let effects = self
                .core
                .as_mut()
                .unwrap()
                .step(Event::Ended(id, end), self.now);
            self.look_at_notices();
            self.writes_out.remove(&id);
            if let Some(file) = self.take_ins.remove(&id) {
                self.looked_at(&file);
            }
            self.spawn(effects);
        }
    }

    /// Without an event, a change or time, the same job over the same records
    /// ends as before. A few starts can come from looks that ended.
    fn starts_with_news(&mut self, job: &Job) {
        let over = (format!("{job:?}"), format!("{:?}", self.records.disk));
        let starts = self.same_starts.entry(over).or_default();
        *starts += 1;
        assert!(*starts < 10, "a job starts again without news: {job:?}");
    }

    /// A take-in of a file that is back has ended: no older question about its
    /// page stands.
    fn looked_at(&mut self, file: &FileKey) {
        let is_back = |at: &String| at == file.as_str();
        for notice in &self.stands {
            if let About::Page(page) = &notice.about
                && matches!(notice.what, What::NoFile(WhyNoFile::GoneWithNews))
                && self.ledger.back.get(page.id()).is_some_and(is_back)
            {
                let why = format!("stands after the look at the file that is back: {notice:?}");
                self.without_reason.push((judge::CAME, why));
            }
        }
        self.ledger.back.retain(|_, at| !is_back(at));
    }

    /// The open calls that can end now: the saves of one store land in the
    /// order of their starts.
    fn free_calls(&self) -> Vec<u64> {
        let mut saves = BTreeSet::new();
        let mut open = self.hub.open_ids();
        open.sort();
        open.retain(|id| Some(*id) != self.held);
        open.retain(|id| {
            let kind = self.hub.open_kind(*id);
            !matches!(kind, Kind::Save | Kind::SaveRecords) || saves.insert(kind)
        });
        open
    }

    /// Holon read this file, but it knows only the text of the last take-in that
    /// ended.
    fn job_hangs(&mut self, file: String) {
        if let Some(page) = self.page_at(&file) {
            let of = |r: &&holon_file_sync::record::FileRecord| r.page.id() == page && r.file.as_str() == file;
            match self.records.disk.files.iter().find(of).map(|r| &r.base) {
                Some(Base::Known { text, .. }) => {
                    self.known_of_page.insert(page, text.to_string());
                }
                Some(Base::None | Base::NotKnown(_)) | None => {
                    self.known_of_page.remove(&page);
                }
            }
        }
        self.ledger.hung_jobs.insert(file);
    }

    fn write_hangs(&mut self, page: &str) {
        let records = self.records.disk.files.iter();
        let of_page = records.filter(|r| r.page.id() == page && matches!(r.base, Base::Known { .. }));
        let files: Vec<String> = of_page.map(|r| r.file.as_str().to_string()).collect();
        for file in files {
            if planted_faults::fault!(
                "holon-file-sync::judge-only-the-take-in-of-a-file-hangs",
                self.disk.text(&file).is_some(),
                false
            ) {
                self.job_hangs(file);
            }
        }
    }

    fn release(&mut self, id: u64, hangs: bool, fault: Fault) {
        let call = self.hub.take(id);
        let of = match &call {
            Call::Read(file) => format!(" of {file:?}"),
            Call::Change(change, _) => format!(" of {:?}", change.path()),
            _ => String::new(),
        };
        let line = format!(
            "{:?} {:?}{of} hangs: {hangs} {fault:?}",
            self.now.awake,
            call.kind()
        );
        self.trace.push(line);
        self.listings += usize::from(call.kind() == Kind::List);
        if let Call::RemoveSlot(slot, decided) = &call
            && self.disk.slot_goes(slot, decided)
        {
            self.hub.put_back(id, call);
            return;
        }
        let fault = match (&call, &self.never_takes) {
            (Call::Apply(change), Some(word)) if format!("{change:?}").contains(word) => {
                Fault::Never
            }
            _ => fault,
        };
        let mut changes = match &call {
            Call::Change(change, _) => vec![change.path().clone()],
            _ => Vec::new(),
        };
        let whole = matches!(&call, Call::List(Scope::Vault));
        let were = self.disk.vault_files();
        let expected = match &call {
            Call::Change(FileChange::Exchange { expect, .. }, _) => Some(expect.text.clone()),
            _ => None,
        };
        let changed = match &call {
            Call::Change(
                FileChange::Exchange { expect, .. } | FileChange::Remove { expect, .. },
                _,
            ) => Some(expect.text.clone()),
            _ => None,
        };
        let call_path = match &call {
            Call::Change(FileChange::Move { to, .. }, _) => Some(to.clone()),
            Call::Change(change, _) => Some(change.path().clone()),
            Call::Read(file) => Some(file.clone()),
            _ => None,
        };
        // Before the read counts: another job can have read the file of this
        // take-in, and Holon does not know that text as its last sync.
        if hangs
            && planted_faults::fault!(
                "holon-file-sync::judge-a-read-of-another-job-is-the-last-sync-of-a-take-in-that-hangs",
                true,
                false
            )
            && let Some(file) = self.looks.get(&self.job_of_call[&id]).cloned()
        {
            self.job_hangs(file);
        }
        if let Call::Read(file) = &call
            && hangs
        {
            let page = (self.disk.text(file.as_str()))
                .and_then(|text| read_outline(text).ok()?.page);
            let of_page = page.and_then(|page| self.known_of_page.get(&page));
            let knew = of_page.or_else(|| self.known.get(file.as_str()));
            let knew = knew.cloned().unwrap_or_default();
            (self.ledger.hung_reads.entry(file.as_str().into())).or_insert(knew);
            // Holon still has these pages, and now it cannot prove that they went.
            let live = |page: &&String| self.store.mem.is_live(&EntityUri::block(page));
            let undecided = planted_faults::fault!(
                "holon-file-sync::judge-a-file-went-before-a-read-hung",
                Vec::from_iter(self.ledger.taken.iter().filter(live).cloned()),
                Vec::new()
            );
            self.ledger.gone_beside_unreadable.extend(undecided);
        }
        if hangs && let Some(page) = self.writes_out.get(&self.job_of_call[&id]).cloned() {
            self.write_hangs(&page);
        }
        self.ledger.hung_listing |= hangs && matches!(call, Call::List(..));
        if let Call::LookAtSlot(slot) = &call
            && hangs
        {
            let rows = self.records.disk.slots.iter();
            let of = rows.filter(|row| row.name == *slot);
            (self.ledger.hung_slots).extend(of.map(|row| row.page.id().to_string()));
        }
        if hangs {
            let file = call_path.as_ref().map(|file| file.as_str().to_string());
            // The job of a file with a new name looks at its old path too.
            if let Some(old) = file.as_ref().filter(|old| self.disk.text(old).is_none())
                && let Some(page) = (self.known.get(old))
                    .and_then(|text| read_outline(text).ok()?.page)
                    .or_else(|| self.ledger.page_called(judge::stem(old)))
            {
                let renamed = self.page_files().into_iter();
                let renamed = renamed.filter(|name| self.page_at(name).as_ref() == Some(&page));
                let renamed: Vec<_> = renamed.map(Some).collect();
                self.ledger.hung.extend(renamed);
            }
            self.ledger.hung.push(file);
        }
        let call_shown = match &call {
            Call::Change(change, _) => {
                let change = format!("{change:?}");
                Some(change.split(' ').next().unwrap().to_string())
            }
            _ => None,
        };
        let slot_of_change = match &call {
            Call::Change(_, slot) => Some(slot.clone()),
            _ => None,
        };
        let moves = matches!(&call, Call::Change(FileChange::Move { .. }, _));
        let moved = match &call {
            Call::Change(FileChange::Move { path, to, .. }, _) => {
                Some([path, to].map(|file| file.as_str().to_string()))
            }
            _ => None,
        };
        let kind = call.kind();
        if matches!(kind, Kind::Apply | Kind::ApplyDecided) || matches!(call, Call::Change(..)) {
            self.same_starts.clear();
        }
        let saved = match &call {
            Call::SaveRecords(changes) => changes.iter().find_map(|change| match change {
                RecordChange::Mark { file, .. } => Some(file.as_str().to_string()),
                RecordChange::Record(record) => Some(record.file.as_str().to_string()),
                _ => None,
            }),
            _ => None,
        };
        if let Call::SaveRecords(changes) = &call {
            for change in changes {
                match change {
                    RecordChange::EndSlot(name) => _ = self.ended_slots.insert(name.clone()),
                    RecordChange::Slot(row)
                        if self.ended_slots.contains(&row.name) && !row.back.is_empty() =>
                    {
                        *self.done.entry(SLOT_AGAIN.into()).or_default() += 1;
                    }
                    _ => {}
                }
            }
        }
        let files_before = (!self.wanted_back.is_empty()).then(|| self.files_view());
        let reply = match call.kind() {
            Kind::View | Kind::Apply | Kind::ApplyDecided | Kind::Save => {
                let view_before = (!self.accepted.is_empty()).then(|| self.store_view());
                if let Call::View(wants) | Call::ApplyDecided(wants, _) = &call {
                    let view = self.store_view();
                    for page in wants.pages.iter().map(|page| page.id()) {
                        let lines = view.get(page).cloned().unwrap_or_default();
                        self.core_read.insert(page.into(), lines);
                    }
                }
                match &call {
                    Call::View(wants) | Call::ApplyDecided(wants, _) => {
                        self.unseen_deletions.retain(|line, page| {
                            !wants.pages.contains(page)
                                && wants.lines.iter().all(|wanted| wanted.line != *line)
                        });
                    }
                    Call::Apply(_) => self.unseen_deletions.clear(),
                    _ => {}
                }
                let before = self.store.mem.clone();
                let reply = self.store.answer(call, fault);
                if let Some(view) = view_before {
                    self.accepted_removal(&view, &before);
                }
                let now = &self.store.mem;
                if let Reply::Apply(Err(_)) | Reply::ApplyDecided(Err(_)) = &reply {
                    let pages = |state: &StoreState| -> BTreeMap<String, String> {
                        (view_of(state).into_iter())
                            .flat_map(|(page, lines)| {
                                let ids = lines.into_iter().filter_map(|line| line.id);
                                ids.map(|id| (id, page.clone())).collect::<Vec<_>>()
                            })
                            .collect()
                    };
                    let after = pages(now);
                    let went = pages(&before).into_iter().filter(|(id, page)| after.get(id) != Some(page));
                    (self.ledger.changed_without_an_answer).extend(went.map(|(id, _)| id));
                }
                let left = |page: &EntityUri| {
                    let line = &before.blocks[page].parent_id;
                    now.is_live(page) && *line != root() && !now.is_live(line)
                };
                let left: Vec<_> = before.pages().into_iter().filter(left).collect();
                if !left.is_empty() {
                    *self.done.entry(LEFT.into()).or_default() += 1;
                }
                // Neither a file nor the store tells the place of a page that went.
                let placed = self.under.len();
                self.under.retain(|page, _| {
                    let is = now.blocks.get(page).map(|b| &b.parent_id);
                    !judge::made_again_without_its_place(before.is_live(page), is)
                });
                *self.excused.entry(judge::PLACE_WENT).or_default() += (placed - self.under.len()) as u64;
                for (page, above) in &mut self.under {
                    let is = now.blocks.get(page).map(|b| &b.parent_id);
                    let had = above.len();
                    above.retain(|a| {
                        let lived = [&before, now].map(|store| store.blocks.contains_key(a));
                        !judge::is_back_without_the_page_below(lived, a, is)
                    });
                    *self.excused.entry(judge::PLACE_ABOVE_WENT).or_default() += (had - above.len()) as u64;
                }
                let gone = before.pages().into_iter().filter(|p| !now.is_live(p));
                self.let_go.extend(gone.map(|page| page.id().to_string()));
                (self.left_a_line).extend(left.iter().map(|page| page.id().to_string()));
                self.places_give_paths();
                reply
            }
            Kind::SaveRecords => self.records.answer(call, fault),
            Kind::Follow => Reply::Follow(Ok(())),
            _ => match &call {
                Call::Read(file)
                    if self.ledger.unreadable.contains(file.as_str())
                        && !self.disk.placeholders.contains(file.as_str()) =>
                {
                    Reply::Read(DiskSeen::Unreadable(Reason("no permission".into())))
                }
                Call::Change(change @ FileChange::Move { .. }, slot) => {
                    let stage = self.twice.remove(&id).map(|_| Stage::Twice);
                    match self.disk.change_step(change, slot, fault, stage) {
                        Ok(end) => Reply::Change(end),
                        Err(_) => {
                            let FileChange::Move { to, .. } = change else {
                                unreachable!("the arm of a move")
                            };
                            self.twice.insert(id, to.as_str().to_string());
                            *self.done.entry("a file is there twice".into()).or_default() += 1;
                            self.hub.put_back(id, call);
                            self.touch_changed(&were);
                            return;
                        }
                    }
                }
                Call::Change(change, _) if self.is_read_only(change) => {
                    *self.done.entry(REFUSES_A_CHANGE.into()).or_default() += 1;
                    self.disk.answer(&call, Fault::Never)
                }
                Call::Keep(_) if self.ledger.read_only.contains("") => {
                    self.disk.answer(&call, Fault::Never)
                }
                _ => self.disk.answer(&call, fault),
            },
        };
        if let Some(before) = files_before
            && let Some(file) = &call_path
        {
            self.emptied_file_is_back(file.as_str(), &before);
        }
        // No notice is excused by it: the test asks for the one refusal itself.
        let never = matches!(&reply, Reply::Apply(Ok(Applied::Never(_))));
        if fault != Fault::None && !never {
            let reason = match &reply {
                Reply::SaveRecords(Err(error)) => error.0.0.clone(),
                Reply::Apply(Err(end)) | Reply::ApplyDecided(Err(end)) => end.0.clone(),
                Reply::List(Err(ListError::Unreadable(why))) => why.0.clone(),
                _ => panic!("no rule judges the notice of a failed {kind:?}"),
            };
            self.ledger.failed.push((saved, reason));
        }
        if let Reply::SaveRecords(Ok(())) = &reply {
            self.saved_went.clone_from(&self.listed_went);
        }
        if let Reply::List(Ok(listing)) = &reply {
            if whole {
                // Holon can have taken off the last file that was there.
                self.count_all_went();
                self.listing_found(listing);
            }
            let conflicts = (listing.files.iter())
                .filter(|l| l.kind == ListedKind::SyncConflict)
                .map(|l| l.file.as_str().to_string());
            self.listed_conflicts.extend(conflicts);
        }
        if let Reply::Change(FileEnd::Changed {
            came_off: Some(off),
            ..
        }) = &reply
            && let Some(changed) = &changed
        {
            let at = call_path.as_ref().unwrap().as_str();
            if let Some(page) = self.page_in(at) {
                let write = (self.disk.clock_ns, off.text.to_string());
                self.last_write.insert(page, write);
            }
            self.file_came_off(at, changed, &off.text);
            if self.disk.text(at).is_none() {
                self.old_file_went(at, &off.text);
                self.old_file_of_a_line_went(&off.text);
                if off.text != *changed && !self.ledger.hung_reads.is_empty() {
                    *self.done.entry(NEW_TEXT_WENT.into()).or_default() += 1;
                }
            }
            if let Some(slot) = &slot_of_change
                && self.disk.text(&slot.0).is_some()
                && self.ledger.unreadable.remove(at)
            {
                self.disk.unread_slots.insert(slot.0.clone());
                *(self
                    .done
                    .entry("a file that nobody can read came off".into()))
                .or_default() += 1;
            }
        }
        if let Reply::Change(FileEnd::Changed {
            came_off: Some(off),
            ..
        }) = &reply
            && let Some(expected) = expected.filter(|text| *text != off.text)
        {
            self.text_came_off(call_path.as_ref().unwrap().as_str(), &expected, &off.text);
        }
        if let (Some([from, to]), Reply::Change(FileEnd::Changed { .. })) = (&moved, &reply)
            && self.ledger.holon_moved(from, to)
        {
            *self.done.entry(OVER_AN_OLD_COPY.into()).or_default() += 1;
        }
        if let (Some(change), Reply::Change(FileEnd::Changed { .. })) = (&call_shown, &reply)
            && change.starts_with("New")
        {
            let home = call_path.as_ref().unwrap().as_str();
            let page = self.page_in(home);
            let unread = (self.ledger.unreadable.iter())
                .find(|file| page.is_some() && *file != home && self.page_in(file) == page)
                .cloned();
            if let Some(file) = unread {
                self.ledger.made_beside_unread.insert(home.into(), file);
            }
        }
        let how = match &call_shown {
            Some(change) => format!("    {change} "),
            None => "    ".into(),
        };
        let ended = match &reply {
            Reply::Read(seen) => Some(format!("{how}ended {seen:?}")),
            Reply::Change(end) => Some(format!("{how}ended {end:?}")),
            Reply::Apply(Ok(applied)) => Some(format!("{how}ended {applied:?}")),
            Reply::ApplyDecided(Ok(applied)) => Some(format!("{how}ended {applied:?}")),
            _ => None,
        };
        if let Some(mut line) = ended {
            line.truncate(line.floor_char_boundary(150));
            self.trace.push(line);
        }
        let of = match &call_path {
            Some(path) => path.as_str().to_string(),
            None => String::new(),
        };
        if let Reply::Change(FileEnd::Changed {
            now: Some(DiskSeen::Text(shown)),
            ..
        }) = &reply
            && let Some(page) = page_in(&shown.text)
        {
            self.first_at.entry(page).or_insert(of.clone());
        }
        match &reply {
            // Nobody gets this text.
            Reply::Read(_) if hangs => {}
            Reply::Read(DiskSeen::Text(shown))
            | Reply::Change(FileEnd::Changed {
                now: Some(DiskSeen::Text(shown)),
                ..
            }) => {
                let text = shown.text.to_string();
                // The job that hangs never tells the net what this one read.
                let keeps = planted_faults::fault!(
                    "holon-file-sync::judge-a-read-of-another-job-counts-as-the-last-sync-in-a-hang",
                    !self.ledger.hung_jobs.contains(&of),
                    true
                );
                if let Some(outline) = read_outline(&text).ok()
                    && let Some(page) = &outline.page
                {
                    // A look at a copy tells nothing about the file of the page.
                    let lines =
                        (!self.ledger.copies.contains(&of)).then(|| view_lines(&outline.lines));
                    if let (Reply::Read(_), Some(lines)) = (&reply, &lines)
                        && self.page_files().contains(&of)
                    {
                        let store = self.store_view();
                        self.ledger.file_text_was_read(page, lines, &store);
                    }
                    self.ledger.holon_looked(page, lines);
                }
                let of_a_copy = planted_faults::fault!(
                    "holon-file-sync::the-judge-takes-the-text-of-a-copy-for-the-last-sync",
                    self.ledger.copies.contains(&of),
                    false
                );
                if let Some(page) = read_outline(&text).ok().and_then(|outline| outline.page)
                    && !of_a_copy
                    && keeps
                {
                    self.read_there(&of, &page);
                    let was = self.known_of_page.insert(page.clone(), text.clone());
                    let was_at = self.read_at.insert(page.clone(), of.clone());
                    if let (Some(was), Some(was_at)) = (was, was_at)
                        && was_at != of
                        && was != text
                        && self.disk.text(&was_at).is_none()
                    {
                        self.new_names.insert(page, was);
                    }
                }
                if let Some(page) = page_in(&text) {
                    self.unseen_names.remove(&(of.clone(), page));
                }
                self.known_stamps.insert(of.clone(), shown.stamp);
                self.known.insert(of, text);
            }
            // Behind a placeholder the last text that Holon read still counts.
            Reply::Read(DiskSeen::Gone(_)) if !self.disk.placeholders.contains(&of) => {
                self.read_as_free.insert(of.clone());
                self.free_not_saved.remove(&of);
                let known = self.known.remove(&of);
                if let Some(text) = &known {
                    (self.ledger.read_before_gone).insert(of.clone(), text.clone());
                }
                self.seen_empty.insert(of);
                let page = known.and_then(|text| read_outline(&text).ok()?.page);
                page.iter()
                    .for_each(|page| self.ledger.holon_looked(page, None));
            }
            Reply::Change(FileEnd::Changed { .. }) if self.disk.text(&of).is_none() => {
                self.seen_empty.insert(of);
            }
            _ => {}
        }
        match &reply {
            Reply::Change(FileEnd::Changed { .. }) if moves => {
                *self.done.entry("Holon renamed a file".into()).or_default() += 1;
                let folder = |path: &str| path.strip_suffix(".outline").map(|p| format!("{p}/"));
                let to = call_path.as_ref().map(|to| to.as_str());
                if let (Some(old), Some(new)) = (folder(changes[0].as_str()), to.and_then(folder)) {
                    for paths in self.paths_given.values_mut() {
                        let below = paths.iter().filter_map(|path| path.strip_prefix(&old));
                        let below = Vec::from_iter(below.map(|rest| format!("{new}{rest}")));
                        paths.extend(below);
                    }
                }
                self.known.remove(changes.remove(0).as_str());
                self.touch_changed(&were);
            }
            Reply::Change(end) if *end != FileEnd::NotNew => self.touched.extend(changes),
            Reply::Read(DiskSeen::Gone(_)) => {
                *self.done.entry("a read found no file".into()).or_default() += 1;
            }
            Reply::Keep(Ok(at)) => {
                let text = self.disk.text(at.as_str()).unwrap().to_string();
                self.copy_came(text);
                self.touched.push(at.clone());
            }
            _ => {}
        }
        self.told.append(&mut self.store.told);
        if !hangs {
            if let (Some(file), Reply::Read(seen)) = (&call_path, &reply) {
                self.was_read(file.as_str(), seen);
            }
            self.hub.end(id, reply);
        } else if let Reply::Change(_) | Reply::Read(_) = &reply {
            self.hung_call = Some((id, reply));
        }
        for (page, lines) in self.store_view() {
            let words = lines.iter().flat_map(|line| words_in(&line.text));
            self.ever_stored.entry(page).or_default().extend(words);
        }
        self.spawn(Vec::new());
    }

    fn file_came_off(&mut self, name: &str, expected: &str, off: &str) {
        let page = |text: &str| Some(read_outline(text).ok()?.page);
        let is_last_sync = expected == off;
        let (Some(Some(expected)), Some(other)) = (page(expected), page(off)) else {
            return;
        };
        let Some(other) = other else {
            // Without an id it is a new file only when a person gave the file
            // of the page another path.
            let has_the_page = |file: &String| {
                file != name
                    && !self.ledger.copies.contains(file)
                    && (self.outline(file)).is_some_and(|o| o.page.as_ref() == Some(&expected))
            };
            if self.page_files().iter().any(has_the_page) {
                self.ledger
                    .off_with_another_page
                    .insert(off.into(), (name.into(), expected.clone()));
                let count = "a new file came off the old path of a renamed one";
                *self.done.entry(count.into()).or_default() += 1;
            }
            return;
        };
        // A line of the old file that the page lacks is in no page.
        let store = self.store_view();
        let lives = |id: &String| {
            (store.values().flatten()).any(|line| line.id.as_ref() == Some(id))
        };
        let line_of = (self.outline(name)).filter(|now| {
            let has = |id: &String| now.lines.iter().any(|line| line.id.as_ref() == Some(id));
            let old = read_outline(off).expect("it has a page").lines;
            has(&other) && old.iter().all(|line| line.id.as_ref().is_some_and(|id| has(id) || !lives(id)))
        });
        if is_last_sync
            && let Some(over) = line_of.and_then(|now| now.page)
        {
            self.ledger.over_its_line.insert(over);
            let count = "a page went over the old file of its line";
            *self.done.entry(count.into()).or_default() += 1;
        }
        if expected != other {
            let came = (name.to_string(), other.clone());
            self.ledger.off_with_another_page.insert(off.into(), came);
            self.ledger.written_over.insert(expected, off.into());
            let count = "the file of another page came off a path";
            *self.done.entry(count.into()).or_default() += 1;
            // A removal: a write that puts a page back is judged in
            // `text_came_off`.
            let has_a_file = |file: &String| self.page_at(file).as_ref() == Some(&other);
            if self.disk.text(name).is_none()
                && self.store.mem.is_live(&EntityUri::block(&other))
                && !self.page_files().iter().any(has_a_file)
            {
                self.off_the_path_of_a_page(&other, name);
            }
        }
    }

    /// SLOTUNREAD1987: the text of a page is only in a slot that nobody could
    /// read up to this rest. For Holon a person deleted the file.
    fn pages_in_unread_slots_went(&mut self) {
        for slot in self.disk.unread_slots.clone() {
            if self.ledger.unread_slots.contains_key(&slot) {
                continue;
            }
            let row = (self.records.disk.slots.iter())
                .find(|row| row.name.0 == slot)
                .expect("a slot with a text has its row");
            self.ledger
                .unread_slots
                .insert(slot.clone(), row.page.id().into());
            let off = read_outline(self.disk.text(&slot).unwrap()).unwrap();
            let Some(page) = off.page.filter(|page| page != row.page.id()) else {
                continue;
            };
            let after = self.files_view();
            if after.contains_key(&page) {
                continue;
            }
            let mut before = after.clone();
            before.insert(page.clone(), view_lines(&off.lines));
            self.ledger.did(Side::Outside, &before, &after);
            self.ledger.put_at.remove(&page);
            self.ledger.gone_beside_unreadable.insert(page.clone());
            let beside = BTreeSet::from([slot]);
            self.ledger.went_beside.insert(page.clone(), (1, beside));
            self.ledger.taken.insert(page);
            let what = "a page went whose text is in a slot that nobody can read";
            *self.done.entry(what.into()).or_default() += 1;
        }
    }

    fn copy_came(&mut self, text: String) {
        let lives = |page: &str| self.store.mem.is_live(&EntityUri::block(page));
        if (self.ledger.written_over.iter()).any(|(page, off)| *off == text && lives(page)) {
            self.off_a_live_page.insert(text);
        }
    }

    /// See [`Seen::unwanted`].
    fn is_unwanted(&self, text: &str) -> bool {
        read_outline(text).is_ok_and(|outline| {
            outline.page.is_some_and(|page| {
                !self.store.mem.is_live(&EntityUri::block(&page))
                    && self.deleted.get(&page) == Some(&view_lines(&outline.lines))
            })
        })
    }

    /// The files that came and went since `were`.
    fn touch_changed(&mut self, were: &[String]) {
        let are = self.disk.vault_files();
        let went = were.iter().filter(|f| !are.contains(f));
        let came = are.iter().filter(|f| !were.contains(f));
        self.touched.extend(went.chain(came).map(|name| path(name)));
    }

    fn text_came_off(&mut self, name: &str, expected: &str, off: &str) {
        self.adopt();
        let page = self.page_at(name).expect("Holon writes only pages");
        let [expected, off] = [expected, off].map(|text| read_outline(text).unwrap());
        self.ledger.came_off.insert(page.clone());
        // Another file came to this path: it says nothing about these lines.
        if expected.page != off.page {
            if expected.page.as_ref() == Some(&page)
                && let Some(other) = off.page
            {
                self.page_stands_again(&page, name, &other);
            }
            return;
        }
        let store = self.store_view().remove(&page).unwrap_or_default();
        let [expected, off] = [expected, off].map(|text| view_lines(&text.lines));
        self.ledger.cut_while_written(&page, &expected, &off);
        self.ledger.paste_came_off(&page, &expected, &off);
        *self
            .excused
            .entry("a line that a text in a slot lacks stays")
            .or_default() += self.ledger.text_came_off(&page, &expected, &off, &store);
    }

    /// One of the calls and events that wait. `false`: nothing waits.
    fn go(&mut self, hangs: bool) -> bool {
        let calls = self.free_calls();
        // The feed of the store keeps its order.
        let feed = usize::from(!self.told.is_empty());
        let of = match hangs {
            true => calls.len(),
            false => calls.len() + self.touched.len() + feed,
        };
        if of == 0 {
            return false;
        }
        let pick = match self.order[self.picks % self.order.len()] {
            LAST => of - 1,
            pick => pick % of,
        };
        self.picks += 1;
        if let Some(id) = calls.get(pick) {
            self.release(*id, hangs, Fault::None);
        } else if pick < calls.len() + self.touched.len() {
            let file = self.touched.remove(pick - calls.len());
            self.tell(Event::FileTouched(file));
        } else {
            let told = self.told.remove(0);
            self.tell(Event::StoreChanged {
                doc: StoreDoc::Global,
                no: told.no,
                pages: told.pages,
                from_device: false,
            });
        }
        let store = &self.store.mem;
        self.ledger.store_has(|| view_of(store));
        self.ledger
            .store_has_again(|| (view_of(store), hidden_of(store).collect()));
        true
    }

    /// The clock goes to the next due time, at most to `limit`. `false`: it is
    /// at the limit.
    fn go_on(&mut self, limit: Duration) -> bool {
        let due = self.core.as_ref().unwrap().next_due();
        let to = due.map_or(limit, |due| due.clamp(self.now.awake, limit));
        let by = to - self.now.awake;
        if !by.is_zero() {
            self.same_starts.clear();
        }
        self.now.awake = to;
        self.now.wall = WallTime(self.now.wall.0 + by.as_millis() as i64);
        self.disk.clock_ns += by.as_nanos() as i128;
        let is_due = due.is_some_and(|due| due <= to);
        if is_due {
            self.tell(Event::Due);
        }
        is_due
    }

    fn pass(&mut self, time: Duration) {
        let limit = self.now.awake + time;
        for _ in 0..STEP_GUARD {
            if !self.go(false) && !self.go_on(limit) && self.parts.is_none() {
                return;
            }
            self.next_part();
        }
        panic!("more than {STEP_GUARD} steps in {time:?}");
    }

    fn store_view(&self) -> View {
        view_of(&self.store.mem)
    }

    #[track_caller]
    fn outline(&self, name: &str) -> Option<Outline> {
        let text = self.disk.text(name)?;
        Some(read_outline(text).unwrap_or_else(|e| panic!("{name}: {e} in {text:?}")))
    }

    /// What the program of a person opens.
    fn can_read(&self, name: &str) -> Option<Outline> {
        let hidden = self.ledger.unreadable.contains(name);
        self.outline(name).filter(|_| !hidden)
    }

    fn page_in(&self, slot: &str) -> Option<String> {
        read_outline(self.disk.text(slot)?).ok()?.page
    }

    fn has_a_file(&self, page: &str) -> bool {
        (self.page_files().iter()).any(|file| self.page_at(file).as_deref() == Some(page))
    }

    fn page_files(&self) -> Vec<String> {
        let mut files = self.disk.vault_files();
        files.retain(|name| {
            !name.contains(".kept-")
                && !name.contains(CONFLICT)
                && self.twice.values().all(|to| to != name)
        });
        files
    }

    fn conflict(&mut self, of: &str) -> Option<()> {
        let mut outline = self.can_read(of)?;
        let stem = of.strip_suffix(".outline").unwrap();
        let name = format!("{stem}{CONFLICT}1.outline");
        if self.disk.text(&name).is_some() {
            return None;
        }
        outline.lines.push(plain_line(0, self.ledger.new_word()));
        let text = text_with(self.disk.text(of).unwrap(), &outline);
        self.disk.create(&name, &text);
        self.touched.push(path(&name));
        Some(())
    }

    fn conflicts_go(&mut self) -> Option<()> {
        let mut files = self.disk.vault_files();
        files.retain(|name| name.contains(CONFLICT) && !self.disk.is_closed(name));
        for name in &files {
            self.disk.remove(name);
            self.listed_conflicts.remove(name);
            self.touched.push(path(name));
        }
        (!files.is_empty()).then_some(())
    }

    fn nobody_can_read(&mut self, names: &[String]) {
        // Holon can have read nothing of a file since it got this name.
        let taken = self.ledger.taken.clone();
        self.ledger.gone_beside_unreadable.extend(taken);
        for name in names {
            if let Some(page) = self.page_at(name) {
                // Holon still knows the page at the path that the file had.
                let is_page =
                    |text: &str| read_outline(text).is_ok_and(|o| o.page.as_ref() == Some(&page));
                let went = (self.known.iter())
                    .filter(|(at, text)| self.disk.text(at).is_none() && is_page(text))
                    .map(|(at, _)| at.clone());
                self.ledger.gone_paths.extend(went);
                if self.ledger.back.get(&page) == Some(name)
                    && !self.store_view().contains_key(&page)
                {
                    self.ledger.back_unread.insert(page.clone());
                }
                self.ledger.gone_beside_unreadable.insert(page);
            }
            self.ledger.unreadable_at_rest.remove(name);
            for (_, files) in self.ledger.went_beside.values_mut() {
                files.remove(name);
            }
            self.ledger.unreadable.insert(name.clone());
            self.ledger.were_unreadable.insert(name.clone());
            self.touched.push(path(name));
        }
    }

    fn all_can_read(&mut self, names: impl IntoIterator<Item = String>) -> Option<()> {
        let mut did = None;
        for name in names {
            self.ledger.unreadable.remove(&name);
            if let Some(page) = self.page_at(&name) {
                self.ledger.back_unread.remove(&page);
            }
            self.touched.push(path(&name));
            did = Some(());
        }
        did
    }

    fn close(&mut self, folder: &str) -> Option<()> {
        self.disk.closed.insert(folder.into());
        let files = self.page_files().into_iter();
        let inside: Vec<_> = files.filter(|name| self.disk.is_closed(name)).collect();
        if inside.is_empty() || inside.iter().any(|f| self.ledger.unreadable.contains(f)) {
            self.disk.closed.remove(folder);
            return None;
        }
        self.nobody_can_read(&inside);
        Some(())
    }

    /// For Holon the same as a person who deletes all files of the folder.
    fn disk_goes(&mut self, folder: &str) -> Option<()> {
        let mut inside = self.page_files();
        inside.retain(|name| (name.strip_prefix(folder)).is_some_and(|rest| rest.starts_with('/')));
        for name in &inside {
            let shown = self.disk.shown(name).unwrap();
            self.lose_file(name);
            self.away.push((name.clone(), shown));
        }
        (!inside.is_empty()).then_some(())
    }

    /// Each file has its old text, time and number.
    fn disk_is_back(&mut self) -> Option<()> {
        let mut did = None;
        for (name, was) in std::mem::take(&mut self.away) {
            if self.bring_back(&name, &was.text).is_some() {
                self.disk.take_number(&name, was.stamp.inode);
                self.disk.set_time(was.stamp.inode, was.stamp.modified_ns);
                did = Some(());
            }
        }
        did
    }

    fn open(&mut self) -> Option<()> {
        let mut inside = self.page_files();
        inside.retain(|name| self.disk.is_closed(name));
        self.disk.closed.clear();
        self.all_can_read(inside)
    }

    /// The page that the file names, or that Holon made of it.
    #[track_caller]
    fn page_at(&self, name: &str) -> Option<String> {
        let named = self.outline(name)?.page;
        named.or_else(|| self.ledger.adopted.get(name).cloned())
    }

    #[track_caller]
    fn files_view(&self) -> View {
        let mut view = View::new();
        for name in self.page_files() {
            let outline = self.outline(&name).unwrap();
            let key = if self.ledger.copies.contains(&name) {
                copy_key(&name)
            } else if self.ledger.new_files.contains(&name) {
                new_key(&name)
            } else {
                self.page_at(&name).expect("each known file has a page")
            };
            // A copy can stand beside a file that goes with its page.
            view.entry(key)
                .or_default()
                .extend(view_lines(&outline.lines));
        }
        view
    }

    fn save(&mut self, name: &str, outline: &Outline) {
        let before = self.files_view();
        let text = text_with(self.disk.text(name).unwrap(), outline);
        if (self.page_at(name)).is_some_and(|page| self.ledger.as_lines.contains_key(&page)) {
            *self.done.entry("Edit in the old file of a line".into()).or_default() += 1;
        }
        self.disk.write_in_place(name, &text);
        self.acted(&before, &self.files_view());
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.decides_again(name, &text);
        self.touched.push(path(name));
        if let Some(page) = self.page_at(name)
            && let Some(old) = self.new_names.remove(&page)
        {
            let by_step = (self.saved_as.as_ref()).is_some_and(|(of, ..)| *of == page);
            let what = match (by_step, old == text) {
                (true, false) => NEWER_AGAIN,
                (true, true) => BEFORE_AGAIN,
                (false, false) => NEWER_BY_HAND,
                (false, true) => BEFORE_BY_HAND,
            };
            *self.done.entry(what.into()).or_default() += 1;
        }
    }

    fn save_as(
        &mut self,
        from: &str,
        to: &str,
        op: Op,
        at: usize,
        gap: NameGap,
    ) -> Option<()> {
        let outline = self.can_read(from)?;
        let page = outline.page?;
        let known = self.known_of_page.get(&page)?.clone();
        let closed = self.disk.is_closed(from) || self.disk.is_closed(to);
        let no_page_file =
            self.ledger.copies.contains(from) || self.ledger.new_files.contains(from);
        if closed
            || no_page_file
            || outline.lines.is_empty()
            || to.is_empty()
            || self.disk.text(to).is_some()
        {
            return None;
        }
        if let NameGap::BothFiles(go) = gap {
            self.copy_file(from, to)?;
            self.edit(to, op, at)?;
            self.saved_as = Some((page.clone(), known, at));
            self.added_by_save_as = self.added_line(to, op);
            let lines = |files: &Self| files.files_view()[&page].clone();
            // The person never read what a write of Holon brings between the saves.
            let old = lines(self);
            self.do_go(go);
            self.lose_file(from);
            let new = lines(self);
            // The person replaced the text of the page and kept no copy of it.
            assert!(!self.ledger.copies.contains(to), "{to} has the page");
            let view = |lines| ledger::View::from([(page.clone(), lines)]);
            (self.ledger).did(Side::Outside, &view(old), &view(new));
            return Some(());
        }
        let text = self.disk.text(from)?.to_string();
        if let NameGap::NoFile(go) = gap {
            self.disk.remove(from);
            self.touched.push(path(from));
            self.do_go(go);
            for name in [from, to] {
                assert_eq!(self.disk.text(name), None, "{name} came between the saves");
            }
            // No call runs before the new name, so Holon never sees it.
            self.disk.create(from, &text);
        }
        self.rename(&[(from.into(), to.into())]);
        // The program makes a new file.
        self.disk.remove(to);
        self.disk.create(to, &text);
        self.edit(to, op, at)?;
        self.saved_over_a_late_write(&page, &text, to);
        self.saved_as = Some((page, known, at));
        self.added_by_save_as = self.added_line(to, op);
        Some(())
    }

    /// LATEWRITEBACK1987: `text` had the last write of Holon for at most 5 s, and
    /// the file with the new name shows nothing that only this write brought.
    fn saved_over_a_late_write(&mut self, page: &str, text: &str, to: &str) {
        const LATE_NS: i128 = 5_000_000_000;
        let Some((at, before)) = self.last_write.get(page) else {
            return;
        };
        let names = |text: &str| -> BTreeSet<String> {
            let lines = read_outline(text).unwrap().lines.into_iter();
            lines.flat_map(|l| word_list(&l.text).into_iter().chain(l.id)).collect()
        };
        let brought = &names(text) - &names(before);
        let shown = names(self.disk.text(to).expect("the program saved it"));
        if self.disk.clock_ns - at <= LATE_NS && brought.is_disjoint(&shown) {
            self.ledger.late_write_back.extend(brought);
        }
    }

    /// The text of the line that `op` just added: the only one without an id.
    fn added_line(&self, name: &str, op: Op) -> Option<String> {
        let adds = matches!(op, Op::Add | Op::AddBelow);
        let lines = self.outline(name).filter(|_| adds)?.lines;
        let mut new = lines.into_iter().filter(|line| line.id.is_none());
        new.next().filter(|_| new.next().is_none()).map(|line| line.text)
    }

    fn save_again(&mut self, words: Again, go: usize) -> Option<()> {
        let (page, known, at) = self.saved_as.clone()?;
        let is_read = |files: &Self| files.known_of_page.get(&page) != Some(&known);
        for _ in 0..100 {
            if !is_read(self) {
                self.do_go(1);
            }
        }
        if !is_read(self) {
            return None;
        }
        self.do_go(go);
        let of_page = |f: &String| {
            !self.ledger.copies.contains(f) && self.page_at(f).as_ref() == Some(&page)
        };
        let name = self.page_files().into_iter().find(of_page)?;
        if words == Again::Newer {
            return self.edit(&name, Op::Replace, at);
        }
        let old = read_outline(&known).unwrap().lines;
        let mut outline = self.can_read(&name)?;
        let was = outline.lines.clone();
        for line in &mut outline.lines {
            let old = old.iter().find(|old| old.id.is_some() && old.id == line.id);
            if let Some(old) = old {
                line.text = old.text.clone();
            }
        }
        // The line that the first save added goes again.
        if let Some(added) = &self.added_by_save_as {
            outline.lines.retain(|line| {
                line.text != *added || old.iter().any(|old| old.id.is_some() && old.id == line.id)
            });
        }
        let same = was.len() == outline.lines.len()
            && was.iter().zip(&outline.lines).all(|(a, b)| a.text == b.text);
        (!same).then(|| self.save(&name, &outline))
    }

    fn save_by_rename(&mut self, name: &str, at: usize, freed: bool) -> Option<()> {
        let mut outline = self.can_read(name)?;
        let line = &mut outline.lines[at];
        line.text = with_word(&line.text, &self.ledger.new_word());
        let before = self.files_view();
        let text = text_with(self.disk.text(name).unwrap(), &outline);
        self.disk.create(name, &text);
        if freed {
            let number = self.freed.take().expect("a person took a file away");
            self.disk.take_number(name, number);
        }
        self.acted(&before, &self.files_view());
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.touched.push(path(name));
        Some(())
    }

    /// A line that the text lacks is no deletion (contract, W3): it stays wanted,
    /// and only the notice about it has a reason.
    fn save_late(&mut self, at: usize) -> Option<()> {
        let slot = self.disk.slots().pop()?.0;
        let text = self.disk.text(&slot).unwrap();
        let mut outline = read_outline(text).unwrap();
        let at = at.checked_rem(outline.lines.len())?;
        let page = outline.page.clone()?;
        let shown = self.files_view().remove(&page).unwrap_or_default();
        for line in outline.lines.drain(at..below(&outline.lines, at).end) {
            // The old text can be from before Holon gave the line its id.
            let same = shown.iter().find(|l| l.text == line.text);
            if let Some(id) = line.id.or_else(|| same?.id.clone()) {
                (self.ledger).line_was_cut_from_old_text(id, &page, &line.text);
            }
            let words = word_list(&line.text).into_iter();
            (self.ledger.cut).extend(words.map(|word| (word, page.clone())));
        }
        self.ledger.came_off.insert(page);
        let (inode, text) = (self.disk.inode_of(&slot)?, text_with(text, &outline));
        self.disk.write_inode(inode, &text).then_some(())
    }

    fn edit(&mut self, name: &str, op: Op, at: usize) -> Option<()> {
        let mut outline = self.can_read(name)?;
        let was = view_lines(&outline.lines);
        self.change(&mut outline, op, at)?;
        self.save(name, &outline);
        for line in was.iter().filter(|line| line.id.is_some()) {
            if let Some(now) = view_lines(&outline.lines).iter().find(|now| now.id == line.id) {
                *self.excused.entry(TYPED_OVER_MOVED).or_default() +=
                    self.ledger.edited_beside_its_new_place(line, &now.text);
            }
        }
        if op == Op::Replace
            && planted_faults::fault!(
                "holon-file-sync::judge-an-edit-takes-a-word-away-that-the-file-did-not-show",
                false,
                true
            )
        {
            let id = &outline.lines[at % outline.lines.len()].id;
            let store = self.store_view();
            let same = store.values().flatten().filter(|l| l.id == *id);
            for word in same.flat_map(|l| word_list(&l.text)) {
                self.ledger.tokens.get_mut(&word).expect("a typed word").at.clear();
            }
        }
        Some(())
    }

    fn change(&mut self, outline: &mut Outline, op: Op, at: usize) -> Option<()> {
        let lines = &mut outline.lines;
        let at = if lines.is_empty() {
            0
        } else {
            at % lines.len()
        };
        if lines.is_empty() && op != Op::Add {
            return None;
        }
        let takes_a_text = planted_faults::fault!(
            "holon-file-sync::judge-a-deleted-line-met-no-text",
            op == Op::Delete,
            false
        );
        if takes_a_text || matches!(op, Op::Append | Op::Replace | Op::CutWords) {
            self.met_texts.push((op, lines[at].text.clone()));
        }
        match op {
            Op::Append => lines[at].text = with_word(&lines[at].text, &self.ledger.new_word()),
            Op::Replace if is_block_text(&lines[at].text) => {
                lines[at].text = with_word(&lines[at].text, &self.ledger.new_word());
            }
            Op::Replace => {
                let word = self.ledger.new_word();
                lines[at].text = fields::with_title(&lines[at].text, |_| word);
            }
            Op::CutWords if lines[at].text.is_empty() => return None,
            Op::CutWords => {
                lines[at].text = fields::with_title(&lines[at].text, |_| String::new());
            }
            Op::Add | Op::AddBelow => {
                let depth = lines.get(at).map_or(0, |l| l.depth);
                let (to, depth) = match op {
                    _ if lines.is_empty() => (0, 0),
                    Op::Add => (below(lines, at).end, depth),
                    _ if is_block_text(&lines[at].text) => (at + 1, depth),
                    _ => (at + 1, depth + 1),
                };
                lines.insert(to, plain_line(depth, self.ledger.new_word()));
            }
            Op::Delete => {
                let same = |l: &&OutlineLine| l.text == lines[at].text;
                let equal = lines.iter().filter(same).count();
                if equal > 1 && !lines[at].text.is_empty() {
                    let done = &mut self.done;
                    *done.entry("Edit deletes one of equal lines".into()).or_default() += 1;
                }
                let end = below(lines, at).end;
                lines.drain(at..end);
            }
            Op::Field(field) => {
                let word = self.ledger.new_word();
                fields::change_line(&mut lines[at], field, &word)?;
                let of = fields::FIELDS.iter().position(|f| *f == field);
                self.met([(fields::CHANGED[of.expect("a field")][0], true)]);
            }
            Op::BringBack => return None,
        }
        Some(())
    }

    fn open_window(&mut self, name: &str) -> Option<()> {
        self.can_read(name)?.page?;
        let text = self.disk.text(name)?.to_string();
        self.window = Some((name.into(), text));
        Some(())
    }

    fn save_window(&mut self, op: Op, at: usize) -> Option<()> {
        let (name, had) = self.window.clone()?;
        if self.disk.is_closed(&name) || self.ledger.unreadable.contains(&name) {
            return None;
        }
        let mut outline = read_outline(&had).unwrap();
        let page = outline.page.clone().expect("the window has a page");
        let there = self.disk.text(&name).map(String::from);
        let of_its_page =
            self.outline(&name).is_some() && self.page_at(&name) == Some(page.clone());
        let has_page = |f: &String| *f != name && self.page_at(f).as_ref() == Some(&page);
        let has_file = self.page_files().iter().any(has_page);
        // The program has no text of a second copy of the page.
        if !of_its_page && has_file && self.copy_of(&page).is_some_and(|copy| copy != name) {
            return None;
        }
        self.change(&mut outline, op, at)?;
        let text = text_with(&had, &outline);
        let mut met = Vec::new();
        if of_its_page {
            let is = self.outline(&name).unwrap();
            let other = |view: View, id: &Option<String>| {
                (view.iter().filter(|(key, _)| **key != page))
                    .any(|(_, lines)| lines.iter().any(|l| l.id == *id))
            };
            let back: Vec<OutlineLine> = (outline.lines.iter())
                .filter(|l| l.id.is_some() && is.lines.iter().all(|i| i.id != l.id))
                .filter(|l| other(self.files_view(), &l.id) || other(self.store_view(), &l.id))
                .cloned()
                .collect();
            met.extend((there.as_ref() != Some(&had)).then_some(OPEN_OLDER));
            met.extend((!back.is_empty()).then_some(OPEN_BRINGS));
            let window = view_lines(&read_outline(&had).unwrap().lines);
            (self.ledger).old_window_saves(&window, &view_lines(&outline.lines));
            self.ledger.second_made(&view_lines(&back));
            self.ledger
                .also_pasted(&view_lines(&is.lines), &view_lines(&back));
            let synced = self.saved_last_sync(&page);
            let stored = self.store_view().remove(&page).unwrap_or_default();
            let mut before = self.files_view();
            let lines = before.get_mut(&page);
            let [in_last_sync, landed, read, of_person] = lines.map_or([false; 4], |lines| {
                (self.ledger).before_the_window(&page, lines, &window, &synced, &stored)
            });
            met.extend(in_last_sync.then_some(OPEN_OVER_SYNCED));
            met.extend(landed.then_some(OPEN_OVER_LANDED));
            met.extend(of_person.then_some(OPEN_OVER_PERSON));
            met.extend(read.then_some(OPEN_OVER_READ));
            self.disk.write_in_place(&name, &text);
            self.ledger.did(Side::Outside, &before, &self.files_view());
            self.touched.push(path(&name));
        } else {
            if there.is_some() {
                met.push(OPEN_OVER);
                self.lose_file(&name);
            }
            if has_file {
                met.push(OPEN_LEFT);
                self.copy_comes(&name, &page, &text);
            } else {
                met.push(OPEN_ALONE);
                self.bring_back(&name, &text)?;
            }
        }
        for what in met {
            *self.done.entry(what.into()).or_default() += 1;
        }
        self.window = Some((name, text));
        Some(())
    }

    fn types(&mut self, typing: Typing, page: &str) -> Option<()> {
        let Typing {
            at,
            in_file,
            go,
            beside,
            ..
        } = typing;
        self.home_of(page)?;
        let gone = match beside {
            Beside::FileGoes(n) => {
                let mut homes = self.page_files();
                homes.retain(|file| {
                    (self.page_at(file)).is_some_and(|other| {
                        other != page && self.home_of(&other).as_ref() == Some(file)
                    })
                });
                Some(homes.get(n.checked_rem(homes.len())?)?.clone())
            }
            Beside::Change(..) => None,
        };
        let mut gone = gone.map(|file| self.page_at(&file).unwrap());
        let mut word_beside = None;
        let mut listings = None;
        for turn in 0..TYPED_TURNS {
            if turn == TURNS_BEFORE {
                self.adopt();
                if let Some(page) = &gone {
                    // Holon can have given the file another name since.
                    match self.home_of(page) {
                        Some(file) => {
                            self.lose_file(&file);
                            listings = Some(self.listings);
                        }
                        None => {
                            let what = "the page had no file when it was to go";
                            *self.done.entry(what.into()).or_default() += 1;
                            gone = None;
                        }
                    }
                } else if let Beside::Change(op, at) = beside {
                    let word = self.ledger.next_word();
                    let did = match in_file {
                        true => self.holon_edit(page, op, at),
                        false => self.home_of(page).and_then(|file| self.edit(&file, op, at)),
                    };
                    word_beside = did.map(|()| word);
                }
            }
            for word in 0..2 {
                self.adopt();
                let typed = match in_file {
                    true => (self.home_of(page)).and_then(|file| self.edit(&file, Op::Append, at)),
                    false => self.holon_edit(page, Op::Append, at),
                };
                if turn == 0 {
                    typed?;
                }
                // Each word is a change of a person, as an edit is.
                self.way.steps += planted_faults::fault!(
                    "holon-file-sync::judge-counts-all-typed-words-as-one-step",
                    1,
                    0
                );
                match word {
                    0 => self.do_go(go),
                    _ => self.pass(Duration::from_millis(500)),
                }
            }
            if let Some(page) = &gone
                && !self.store.mem.is_live(&EntityUri::block(page))
                && let Some(before) = listings.take()
            {
                let count = self.listings - before;
                let what = "a page went while a person typed into another one";
                *self.done.entry(what.into()).or_default() += 1;
                *self
                    .done
                    .entry(format!("{what}, listings: {count}"))
                    .or_default() += 1;
                if count > LISTINGS_OF_A_DELETION {
                    let why = format!("{page} went after {count} listings");
                    self.without_reason.push((judge::HELD_BACK, why));
                }
            }
        }
        let has_landed = |files: &Self| match (&gone, &word_beside) {
            (Some(page), _) => !files.store.mem.is_live(&EntityUri::block(page)),
            (None, Some(word)) => {
                let is_there = match in_file {
                    true => files.files_view(),
                    false => files.store_view(),
                };
                let mut lines = is_there.values().flatten();
                lines.any(|line| word_list(&line.text).contains(word))
            }
            (None, None) => true,
        };
        if word_beside.is_some() && has_landed(self) {
            let what = match in_file {
                true => "a change of Holon landed while a person typed into the file",
                false => "a change of the file landed while a person typed in Holon",
            };
            *self.done.entry(what.into()).or_default() += 1;
        }
        let nothing_waits = self.ledger.hung.is_empty()
            && self.ledger.unreadable.is_empty()
            && self.disk.closed.is_empty()
            && !self.messages_lost;
        if nothing_waits && !has_landed(self) {
            self.pass(LANDS_ALONE);
            if has_landed(self) {
                let why = format!("{beside:?} landed only after the last typed word");
                self.without_reason.push((judge::HELD_BACK, why));
            }
        }
        Some(())
    }

    /// The file of the page that a program can open, no copy.
    fn home_of(&self, page: &str) -> Option<String> {
        self.page_files().into_iter().find(|file| {
            !self.ledger.copies.contains(file)
                && !self.ledger.new_files.contains(file)
                && self.can_read(file).is_some()
                && self.page_at(file).as_deref() == Some(page)
        })
    }

    fn shift_in(&mut self, name: &str, shift: Shift) -> Option<()> {
        let mut outline = self.can_read(name)?;
        let lines = &mut outline.lines;
        let depths: Vec<usize> = lines.iter().map(|l| l.depth).collect();
        let shifted = shifted(&depths, shift)?;
        let with_below = |at: &usize| lines[*at..below(lines, *at).end].to_vec();
        let new: Vec<OutlineLine> = shifted.new.iter().flat_map(with_below).collect();
        let first = shifted.old[0];
        lines.splice(first..first + new.len(), new);
        self.save(name, &outline);
        Some(())
    }

    fn shift_holon(&mut self, page: &str, shift: Shift) -> Option<()> {
        let id = EntityUri::block(page);
        if !self.store.mem.is_live(&id) {
            return None;
        }
        let lines = self.store.mem.subtree(&id).split_off(1);
        let depths: Vec<usize> = self.store_view()[page].iter().map(|l| l.depth).collect();
        let Shifted { new, moves, .. } = shifted(&depths, shift)?;
        let at = new.iter().position(|n| *n == moves[0]).unwrap();
        let writes: Vec<BlockWrite> = (at..at + moves.len())
            .map(|k| BlockWrite::Move {
                block: lines[new[k]].block.id.clone(),
                place: Place {
                    parent: lines[new[k]].place.parent.clone(),
                    after: k.checked_sub(1).map(|k| lines[new[k]].block.id.clone()),
                },
            })
            .collect();
        self.holon(&writes)
    }

    /// Whether the store merges the texts of a line.
    pub fn merges(&mut self, merges: bool) {
        self.ledger.no_merge = !merges;
        self.ports.merge = self.ledger.merge_of_store();
    }

    /// Holon gets one word more for the line, wherever the line is now.
    fn type_into(&mut self, line: &OutlineLine) {
        let id = line.id.as_ref().map(|id| EntityUri::block(id));
        let Some(block) = id.filter(|id| self.store.mem.is_live(id)) else {
            *self.done.entry("Typed did nothing".into()).or_default() += 1;
            return;
        };
        let old = self.store.mem.blocks[&block].content.clone();
        let text = |text: String| BlockWrite::SetField {
            block: block.clone(),
            field: BlockWriteField::Content,
            value: Some(Value::String(text)),
        };
        let new = format!("{old} {}", self.ledger.new_word());
        self.trace
            .push(format!("  Holon types {new:?} into {block:?}"));
        let what = match self.hub.open_ids().is_empty() {
            true => "Typed",
            false => "Typed beside an open call",
        };
        *self.done.entry(what.into()).or_default() += 1;
        self.holon(&[text(new)]);
        if planted_faults::fault!(
            "holon-file-sync::world-the-older-text-of-a-carried-line-stands-alone",
            false,
            true
        ) {
            self.store.change(&[], &[text(old)]);
            self.told.append(&mut self.store.told);
        }
    }

    /// The page and the text in the store of a line whose id stands in no other
    /// file than this one of its page.
    fn alone_with_its_id(&self, name: &str, id: &str) -> Option<(String, String)> {
        let page = self.outline(name)?.page?;
        let has = |l: &OutlineLine| l.id.as_deref() == Some(id);
        let others = self.page_files().into_iter().filter(|path| path != name);
        let mut outlines = others.filter_map(|path| self.outline(&path));
        let elsewhere = outlines.any(|outline| outline.lines.iter().any(has));
        let store = self.store_view();
        let line = store.get(&page)?.iter().find(|l| l.id.as_deref() == Some(id))?;
        (!elsewhere).then(|| (page, line.text.clone()))
    }

    /// Returns the lines that the file loses, as it had them.
    fn cut(&mut self, name: &str, carried: &[OutlineLine]) -> Vec<Line> {
        let Some(mut outline) = self.outline(name) else {
            return Vec::new();
        };
        let before = view_lines(&outline.lines);
        let synced = self.known.get(name).and_then(|text| read_outline(text).ok());
        let synced = synced.map_or(Vec::new(), |outline| outline.lines);
        for line in carried.iter().filter(|l| find(&outline.lines, l).is_some()) {
            let (Some(id), Some(shown)) = (&line.id, find(&synced, line)) else {
                continue;
            };
            let shown = &synced[shown].text;
            if let Some((page, now)) = self.alone_with_its_id(name, id) {
                self.ledger.cut_beside_its_copy(id, &page, shown, &now);
            }
        }
        self.count_copies_in_slots(carried);
        take_out(&mut outline, carried);
        let after = view_lines(&outline.lines);
        self.save(name, &outline);
        let gone = |line: &Line| line.id.is_some() && after.iter().all(|l| l.id != line.id);
        before.into_iter().filter(gone).collect()
    }

    /// A slot shows a line with this text, and the store has it on another page
    /// with another text.
    fn count_copies_in_slots(&mut self, carried: &[OutlineLine]) {
        let store = self.store_view();
        let elsewhere = |page: &str, line: &OutlineLine| {
            (store.iter().filter(|(other, _)| *other != page))
                .flat_map(|(_, lines)| lines)
                .any(|l| l.id.is_some() && l.id == line.id && l.text != line.text)
        };
        let shown = (self.records.disk.slots.iter())
            .filter_map(|row| match &row.old {
                Base::Known { text, .. } => Some((row.page.id(), read_outline(text).ok()?)),
                _ => None,
            })
            .flat_map(|(page, old)| old.lines.into_iter().map(move |line| (page, line)))
            .filter(|(page, l)| {
                (carried.iter()).any(|c| c.id == l.id && c.text == l.text) && elsewhere(page, l)
            })
            .count();
        if shown > 0 {
            *self.done.entry(COPY_IN_SLOT.into()).or_default() += 1;
        }
    }

    fn paste(&mut self, name: &str, behind: Option<&OutlineLine>, carried: &[OutlineLine]) {
        let mut outline = self
            .outline(name)
            .expect("only Holon acts between the saves");
        let page = outline.page.as_deref().map(EntityUri::block);
        if let Some(page) = page.filter(|page| self.store.mem.is_live(page)) {
            let above = self.store.mem.above(&page);
            let ids = carried.iter().filter_map(|l| l.id.clone());
            let below = ids.filter(|id| above.iter().any(|b| b.id == EntityUri::block(id)));
            self.ledger.pasted_below_itself.extend(below);
        }
        let there = view_lines(&outline.lines);
        self.ledger.also_pasted(&there, &view_lines(carried));
        put_in(&mut outline, behind, carried);
        self.save(name, &outline);
    }

    fn carry(&mut self, from_name: &str, to_name: &str, carry: Carried) -> Option<()> {
        let from = self.can_read(from_name)?.lines;
        let to = self.can_read(to_name)?.lines;
        if from.is_empty() {
            return None;
        }
        let one_file = from_name == to_name;
        if one_file && carry.what == CarryWhat::Copy {
            return None;
        }
        let at = carry.at % from.len();
        let end = match carry.what {
            CarryWhat::CutAlone | CarryWhat::Copy => at + 1,
            CarryWhat::CutWithAllBelow | CarryWhat::CutLastChildBeside => below(&from, at).end,
        };
        let carried = &from[at..end];
        let mut pasted = carried.to_vec();
        if carry.what == CarryWhat::CutLastChildBeside {
            let child = carried.iter().rposition(|l| l.depth == from[at].depth + 1)?;
            for line in &mut pasted[child..] {
                line.depth -= 1;
            }
        }
        // No text has an id two times.
        if !one_file && carried.iter().any(|l| find(&to, l).is_some()) {
            return None;
        }
        let mut to = to;
        if one_file {
            to.retain(|l| !carried.contains(l));
            // The line stays where it was, or no other one is there.
            if to.is_empty()
                || at
                    .checked_sub(1)
                    .is_some_and(|at| from[at] == to[carry.to_at % to.len()])
            {
                return None;
            }
        }
        let deleted =
            |word: &String| (self.ledger.tokens.get(word)).is_some_and(|token| token.at.is_empty());
        let words = word_list(&carried[0].text);
        if one_file && carried[0].id.is_none() && words.iter().any(deleted) {
            *self.done.entry(NO_ID_DELETED_AND_MOVED.into()).or_default() += 1;
            self.ledger.moved_without_id(&words);
        }
        let behind = to.get(carry.to_at % to.len().max(1));
        if let Some(Typed::BeforeTheSaves(go)) = carry.typed {
            self.type_into(&carried[0]);
            self.do_go(go);
        }
        if let Some(Typed::IntoTheLast { go, .. }) = carry.typed {
            self.type_into(&carried[carried.len() - 1]);
            self.do_go(go);
        }
        let between = |files: &mut Self| {
            if let Some(Typed::BetweenTheSaves(go)) = carry.typed {
                files.do_go(go);
                files.type_into(&carried[0]);
            }
            files.do_go(carry.between);
            if let Some(Typed::IntoTheLast { stop, .. }) = carry.typed {
                stop.into_iter().for_each(|older| files.crash(older));
            }
        };
        let cuts = carry.what != CarryWhat::Copy;
        let open_call = self.core.as_ref().is_some_and(|core| {
            core.notices().iter().any(|n| match (&n.about, &n.what) {
                (About::File(file), What::WriteWaits(why)) => {
                    file.as_str() == from_name && why.0.starts_with(judge::END_NOT_KNOWN)
                }
                _ => false,
            })
        });
        // The records of the stop still say that the file is being taken in.
        let open_call = open_call
            || planted_faults::fault!(
                "holon-file-sync::judge-a-line-cut-back-after-a-stop-in-its-take-in-has-no-limit",
                self.ledger.stopped_in_doubt
                    && (self.records.disk.files.iter())
                        .any(|row| row.file.as_str() == from_name && row.being_taken_in.is_some()),
                false
            );
        let has_field = carried.iter().any(fields::line_has_field);
        self.met([(fields::FIELDS_CARRIED, !one_file && has_field)]);
        if !cuts {
            self.ledger.second_made(&view_lines(carried));
            if let Some(page) = self.page_at(from_name) {
                self.ledger.copied_out_of(&page, &view_lines(carried));
            }
        }
        if one_file && carry.paste_first {
            let mut outline = self.outline(from_name)?;
            take_out(&mut outline, carried);
            put_in(&mut outline, behind, &pasted);
            self.save(from_name, &outline);
        } else {
            let mut off = Vec::new();
            if cuts && !carry.paste_first {
                off = self.cut(from_name, carried);
                between(self);
            }
            // Holon can have taken the file away.
            self.disk.text(to_name)?;
            let at_paste = match cuts && carry.paste_first {
                true => view_lines(&self.outline(from_name)?.lines),
                false => off.clone(),
            };
            let synced = (self.page_at(from_name)).map(|page| self.saved_last_sync(&page));
            self.paste(to_name, behind, &pasted);
            if cuts && carry.paste_first {
                between(self);
                off = self.cut(from_name, carried);
            }
            let now = self.files_view();
            if !one_file {
                let synced = synced.unwrap_or_default();
                let [older, lost, landed] =
                    (self.ledger).moved_with_old_texts(&off, &now, &at_paste, &synced);
                *self.excused.entry(PASTED_OVER_LANDED).or_default() += landed;
                let words = Vec::from_iter(self.ledger.landed_words.keys().cloned());
                self.went_unseen(PASTED_OVER_LANDED, &words.join(" "));
                *self.done.entry(PASTED_OLDER.into()).or_default() += u64::from(older > 0);
                *self.excused.entry(OLDER_AFTER_A_STOP).or_default() += lost;
                if cuts && open_call {
                    self.ledger.carried_in_open_call(carried, &now);
                }
            }
        }
        if let Some(Typed::AfterTheSaves(go)) = carry.typed {
            self.do_go(go);
            self.type_into(&carried[0]);
        }
        Some(())
    }

    fn met<const N: usize>(&mut self, all: [(&str, bool); N]) {
        for (what, _) in all.into_iter().filter(|(_, is)| *is) {
            *self.done.entry(what.into()).or_default() += 1;
        }
    }

    fn do_go(&mut self, times: usize) {
        self.ledger.holon_listened();
        for _ in 0..times {
            if !self.go(false) {
                self.go_on(self.now.awake + Duration::from_secs(1));
            }
            self.next_part();
        }
    }

    /// Holon's move of this line has reached the file.
    fn go_until_moved(&mut self, line: &str, file: &str) {
        let mark = format!("<<{line}>>");
        for _ in 0..STEP_GUARD {
            if self.disk.text(file).unwrap().contains(&mark) {
                return;
            }
            self.step(Step::Go(1));
        }
        panic!("{line} never comes to {file}: {:#?}", self.trace);
    }

    /// `None`: no call of this kind comes.
    fn fails(&mut self, kind: Kind, fault: Fault) -> Option<()> {
        for _ in 0..STEP_GUARD {
            let calls = self.free_calls();
            let next = (calls.iter()).find(|id| self.hub.open_kind(**id) == kind);
            if let Some(id) = next {
                self.release(*id, false, fault);
                return Some(());
            }
            self.do_go(1);
        }
        None
    }

    fn hold_removal(&mut self) -> Option<()> {
        for _ in 0..STEP_GUARD {
            let calls = self.free_calls();
            let removal = |id: &&u64| self.hub.open_kind(**id) == Kind::RemoveSlot;
            self.held = calls.iter().find(removal).copied();
            if self.held.is_some() {
                self.ledger.hung.push(None);
                return Some(());
            }
            self.do_go(1);
        }
        None
    }

    fn landing(&self) -> Option<u64> {
        (self.free_calls().into_iter())
            .find(|id| matches!(self.hub.open_kind(*id), Kind::Apply | Kind::ApplyDecided))
    }

    fn to_landing(&mut self) -> Option<()> {
        for _ in 0..STEP_GUARD {
            if self.landing().is_some() {
                return Some(());
            }
            self.do_go(1);
        }
        None
    }

    fn hold_landed(&mut self) -> Option<()> {
        for _ in 0..STEP_GUARD {
            let Some(change) = self.landing() else {
                self.do_go(1);
                continue;
            };
            let before = self.hub.open_ids();
            self.release(change, false, Fault::None);
            let looks = |id: &u64| !before.contains(id) && self.hub.open_kind(*id) == Kind::View;
            self.held = self.hub.open_ids().into_iter().find(looks);
            if self.held.is_some() {
                self.ledger.hung.push(None);
                return Some(());
            }
        }
        None
    }

    /// A person gives the first line of this file a new word. While the job that
    /// read it waits for the store, the line goes from the file, and Holon gets
    /// the same word. Returns the word.
    fn give_to_holon_during_a_take_in(&mut self, name: &'static str, page: &str) -> String {
        self.step(Step::Edit(name, Op::Replace, 0));
        let word = format!("w{}", self.ledger.words);
        let asks_store = |files: &Self| {
            let calls = files.free_calls();
            (calls.iter()).any(|id| files.hub.open_kind(*id) == Kind::View)
        };
        for _ in 0..STEP_GUARD {
            if asks_store(self) {
                break;
            }
            self.do_go(1);
        }
        assert!(asks_store(self), "no job asks the store");
        self.step(Step::Edit(name, Op::Delete, 0));
        let lines = self.store.mem.subtree(&EntityUri::block(page)).split_off(1);
        self.holon(&[BlockWrite::SetField {
            block: lines[0].block.id.clone(),
            field: BlockWriteField::Content,
            value: Some(Value::String(word.clone())),
        }])
        .expect("Holon has the line");
        word
    }

    /// A job keeps a copy, and one more listing ends before this call does.
    fn list_before_the_keep_ends(&mut self) {
        let open = |files: &Self, kind| {
            let calls = files.free_calls();
            calls.iter().any(|id| files.hub.open_kind(*id) == kind)
        };
        for _ in 0..STEP_GUARD {
            if open(self, Kind::Keep) {
                break;
            }
            self.do_go(1);
        }
        assert!(open(self, Kind::Keep), "no job keeps a copy");
        self.tell(Event::WatchLost);
        assert!(open(self, Kind::List), "no listing beside the job");
        self.fails(Kind::List, Fault::None);
        assert!(open(self, Kind::Keep), "the copy is kept already");
    }

    /// Before a step and a judge: the new files that have a page now.
    fn adopt(&mut self) {
        self.ledger.as_lines = self.pages_as_lines();
        let store = self.store_view();
        for (named, words) in &self.read_and_gone {
            let is_it = |page: &String, lines: &[Line]| match named {
                Some(named) => named == page,
                None => {
                    let has = lines.iter().flat_map(|l| words_in(&l.text)).collect();
                    !words.is_empty() && words.is_subset(&has)
                }
            };
            let made = store.iter().filter(|(page, lines)| {
                !self.ledger.tokens.contains_key(*page) && is_it(page, lines)
            });
            self.ledger.taken.extend(made.map(|(page, _)| page.clone()));
        }
        for name in self.ledger.new_files.clone() {
            // Holon can have taken the file away.
            let names = |file: &String| Some((file.clone(), self.outline(file)?.page));
            let names = BTreeMap::from_iter(self.ledger.new_files.iter().filter_map(names));
            if !names.contains_key(&name) {
                continue;
            }
            let Some(page) = (self.ledger).page_of_new(&name, &names, &self.store_view()) else {
                continue;
            };
            let twin = |other: &&String| {
                **other != name && names.get(*other).is_some_and(|n| n.as_ref() == Some(&page))
            };
            let twins = Vec::from_iter(self.ledger.new_files.iter().filter(twin).cloned());
            if self.ledger.has_path(&name, &page) {
                self.ledger.both_made(&page);
                *self.excused.entry(judge::ONE_PATH).or_default() += 1;
            }
            if names[&name].is_none() && self.ledger.emptied.contains(&new_key(&name)) {
                *self.excused.entry(ledger::EMPTIED_BEFORE_IDS).or_default() += 1;
            }
            self.ledger.has_a_page(&name, &page, &twins);
        }
        for (path, old) in self.ledger.adopted.clone() {
            let Some(page) = self.outline(&path).and_then(|file| file.page) else {
                continue;
            };
            let both = [&page, &old].iter().all(|page| store.contains_key(*page));
            if self.ledger.renamed_before_ids.contains(&old) && page != old && both {
                self.ledger.has_a_page_of_its_new_name(&path, &page, &store);
            }
        }
        self.new_texts_end();
        for copy in self.ledger.twins.clone() {
            let notices = self.core.as_ref().map_or(Vec::new(), FileSync::notices);
            let refused_for_it = |n: &Notice| match (&n.about, &n.what) {
                (About::File(file), What::Refused(Cause::SecondFile { home }))
                    if home.as_str() == copy =>
                {
                    Some(file.as_str().to_string())
                }
                _ => None,
            };
            let refused = |n: &Notice| {
                matches!((&n.about, &n.what), (About::File(file), What::Refused(_))
                    if file.as_str() == copy)
            };
            // Holon read the copy alone: nobody can read the other one.
            let unread = || {
                let page = self.page_at(&copy)?;
                (self.page_files().into_iter()).find(|file| {
                    *file != copy
                        && self.page_at(file).as_ref() == Some(&page)
                        && self.ledger.unreadable.contains(file)
                        && (self.known.get(file)).and_then(|text| page_in(text)).as_ref()
                            != Some(&page)
                        && self.known.contains_key(&copy)
                        && !notices.iter().any(refused)
                })
            };
            let old = notices.iter().find_map(refused_for_it).or_else(unread);
            let Some(old) = old.filter(|_| self.ledger.copies.contains(&copy)) else {
                continue;
            };
            let [new_file, old_file] = [&copy, &old].map(|f| self.outline(f));
            // A person can have taken one of the two away since.
            let (Some(new_file), Some(old_file)) = (new_file, old_file) else {
                continue;
            };
            let page = new_file.page.clone().expect("a copy names its page");
            let lines = [new_file, old_file].map(|f| view_lines(&f.lines));
            self.ledger
                .twin_is_home(&page, [&copy, &old], lines.each_ref().map(Vec::as_slice));
            *self
                .excused
                .entry("a twin is the file of the page")
                .or_default() += 1;
        }
    }

    /// A free path, also when it was one of a deleted file.
    fn new_file(&mut self, name: &str, page: Option<&str>) -> Option<()> {
        // A file with the id of a page of today is a copy.
        let known = |page: &str| self.ledger.tokens.contains_key(page);
        let taken = name.is_empty() || self.disk.text(name).is_some();
        if taken || page.is_some_and(known) {
            return None;
        }
        let title = name.strip_suffix(".outline").unwrap();
        let title = title.rsplit('/').next().unwrap();
        let words = [0, 1].map(|depth| plain_line(depth, self.ledger.new_word()));
        let outline = Outline {
            page: page.map(String::from),
            title: Some(title.into()),
            lines: words.to_vec(),
            ..Outline::default()
        };
        // A text without an id at the path of a page is the file of this page
        // (PATHTAKEN1987).
        let was = |(path, text): &(String, String)| {
            (path == name).then(|| read_outline(text).unwrap().page)?
        };
        let old =
            (self.lost.iter().rev().find_map(was)).filter(|_| !self.lost_copies.contains(name));
        let old = old.filter(|p| self.store.mem.is_live(&EntityUri::block(p)));
        let unseen = |p: &String| self.unseen_names.contains(&(name.into(), p.clone()));
        let was_unseen = page.is_none()
            && old.as_ref().is_some_and(unseen)
            && planted_faults::fault!(
                "holon-file-sync::judge-holon-knows-each-name-of-a-file",
                true,
                false
            );
        let old = old.filter(|_| !was_unseen);
        if was_unseen {
            *self.excused.entry(ledger::NAME_NOT_SEEN).or_default() += 1;
        }
        let lost_id = (page.is_none())
            .then(|| self.lost_id(name, &outline))
            .flatten();
        // The person moved the file of the page away: this one is a new page
        // (NEWATOLDPATH1987).
        let moved = |p: &String| {
            (self.page_files().iter()).any(|file| self.page_at(file).as_ref() == Some(p))
        };
        let old = old.filter(|p| !moved(p));
        let old = old
            .or_else(|| self.page_that_was_at(name))
            .filter(|p| page.is_none() && !self.went_with_all(p));
        let before = self.files_view();
        self.disk.create(name, &write_outline(&outline));
        match old {
            Some(old) => {
                self.ledger.taken.remove(&old);
                self.ledger.adopted.insert(name.into(), old);
            }
            None => _ = self.ledger.new_files.insert(name.into()),
        }
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.touched.push(path(name));
        if let Some(lost) = lost_id.filter(|_| self.ledger.new_files.contains(name)) {
            let copy = self.last_file_of(name, &lost.page).expect("it has the id");
            if self.refused_copies.get(&copy) == Some(&lost.page) {
                self.loses_its_id(name, &copy, lost);
                *self.excused.entry(LOST_ITS_ID).or_default() += 1;
            } else {
                self.either.insert(name.into(), lost);
                *self.excused.entry(BEFORE_THE_END).or_default() += 1;
            }
        }
        self.pages_at_new_files();
        Some(())
    }

    /// Holon has saved that the page went with all others: no other file is its
    /// file now.
    fn went_with_all(&self, page: &str) -> bool {
        self.all_went.contains_key(page) && self.saved_went.contains(page)
    }

    /// A listing of the whole vault decides about the files that went: beside a
    /// known file each is a deletion of its own.
    fn listing_found(&mut self, listing: &Listing) {
        if !listing.still || !listing.unreadable.is_empty() {
            return;
        }
        let listed = |file: &String| listing.files.iter().any(|l| l.file.as_str() == file);
        let hides_all = planted_faults::fault!(
            "holon-file-sync::judge-an-emptied-vault-is-not-seen-beside-an-unread-file",
            self.none_left,
            false
        );
        if hides_all || !(self.page_files().iter()).any(|file| self.is_known(file) && listed(file)) {
            self.listed_went.extend(self.all_went.keys().cloned());
            return;
        }
        let mut before = self.files_view();
        for (page, path) in std::mem::take(&mut self.all_went) {
            if self.listed_went.contains(&page) {
                self.all_went.insert(page, path);
                continue;
            }
            let text = self.lost.iter().rfind(|(at, _)| *at == path);
            let (_, text) = text.expect("a file that went has its text");
            before.insert(page.clone(), view_lines(&read_outline(text).unwrap().lines));
            if planted_faults::fault!(
                "holon-file-sync::judge-a-page-that-went-one-by-one-still-has-its-file",
                true,
                false
            ) {
                self.ledger.file_went(&page);
            }
            let what = "a file is back before a listing, so the others went one by one";
            *self.excused.entry(what).or_default() += 1;
        }
        self.ledger
            .did(Side::Outside, &before, &self.files_view());
    }

    /// The file that has the page while none is at `name`.
    fn last_file_of(&self, name: &str, page: &str) -> Option<String> {
        self.page_files().into_iter().find(|file| {
            file != name
                && !self.ledger.copies.contains(file)
                && self.page_at(file).as_deref() == Some(page)
        })
    }

    /// `None`: Holon saw that the path was empty, or it did not read the copy
    /// while it was one. Then the text at the path is a new page.
    fn lost_id(&self, name: &str, new: &Outline) -> Option<LostId> {
        let mut texts = (self.left_paths.iter().rev()).filter(|(path, _)| path == name);
        let last = &texts.clone().next()?.1;
        let page = texts.find_map(|(_, text)| page_in(text))?;
        let copy = self.last_file_of(name, &page)?;
        let read = [&self.read_copies, &self.refused_copies]
            .iter()
            .any(|copies| copies.get(&copy) == Some(&page));
        let live = self.store.mem.is_live(&EntityUri::block(&page));
        (read && live && !self.gone_seen.contains(name)).then(|| LostId {
            had: view_lines(&read_outline(last).unwrap().lines),
            in_store: self.store_view().remove(&page).unwrap(),
            new: view_lines(&new.lines),
            page,
        })
    }

    /// For Holon the text at the path only lost the id: it stays the file of
    /// the page, and the copy stays one.
    fn loses_its_id(&mut self, name: &str, copy: &str, lost: LostId) {
        let LostId {
            page,
            had,
            in_store,
            new,
        } = lost;
        self.stands_for(name, &page);
        let in_copy = view_lines(&self.outline(copy).unwrap().lines);
        self.ledger
            .is_still_a_copy(&page, copy, in_copy, [had.clone(), in_store].concat());
        let [had, new] = [had, new].map(|lines| View::from([(page.clone(), lines)]));
        self.ledger.did(Side::Outside, &had, &new);
    }

    /// The store or the id in the file shows which end the new texts of
    /// `either` have.
    fn new_texts_end(&mut self) {
        for (name, lost) in std::mem::take(&mut self.either) {
            if !self.ledger.new_files.contains(&name) {
                if self.ledger.adopted.contains_key(&name) {
                    *self.excused.entry(THEN_A_NEW_ONE).or_default() += 1;
                }
                continue;
            }
            let key = BTreeSet::from([new_key(&name)]);
            let own = |w: &String| self.ledger.tokens.get(w).is_some_and(|t| t.at == key);
            let store = self.store_view().remove(&lost.page).unwrap_or_default();
            let is_page = self
                .outline(&name)
                .is_some_and(|o| o.page.as_ref() == Some(&lost.page))
                || store
                    .iter()
                    .flat_map(|l| word_list(&l.text))
                    .any(|w| own(&w));
            match self.last_file_of(&name, &lost.page) {
                Some(copy) if is_page => {
                    self.loses_its_id(&name, &copy, lost);
                    *self.excused.entry(THEN_ITS_PAGE).or_default() += 1;
                }
                Some(_) => _ = self.either.insert(name, lost),
                None => {}
            }
        }
    }

    /// After a new file or a new page: see [`Ledger::same_path`].
    fn pages_at_new_files(&mut self) {
        let files = self.page_files();
        let with_file: BTreeSet<String> = files.iter().filter_map(|f| self.page_at(f)).collect();
        let no_page = |f: &&String| self.outline(f).is_some_and(|o| o.page.is_none());
        let mem = &self.store.mem;
        let mut same = Vec::new();
        for name in self.ledger.new_files.iter().filter(no_page) {
            for page in mem.children.get(&root()).into_iter().flatten() {
                let title = &mem.blocks[page].content;
                let path = format!("{}.outline", ledger::file_name(title));
                if path == *name && !with_file.contains(page.id()) {
                    same.push((name.clone(), page.id().to_string()));
                }
            }
        }
        for (name, page) in same {
            self.ledger.same_path.entry(name).or_default().insert(page);
        }
    }

    /// The page that Holon last read at this path, when no file is left of it.
    fn page_that_was_at(&self, name: &str) -> Option<String> {
        let page = read_outline(self.known.get(name)?).unwrap().page?;
        let has_page = |f: &String| self.page_at(f).as_ref() == Some(&page);
        let live = self.store.mem.is_live(&EntityUri::block(&page));
        let there = self.page_files().iter().any(has_page);
        (live && !there && !self.went_with_all(&page)).then_some(page)
    }

    /// The same for the new files that are there (PATHTAKEN1987).
    fn stand_in(&mut self) {
        for name in self.ledger.new_files.clone() {
            if self.outline(&name).is_some_and(|o| o.page.is_none())
                && let Some(page) = self.page_that_was_at(&name)
            {
                self.stands_for(&name, &page);
            }
        }
    }

    /// The person put this file without an id at the path of the page.
    fn stands_for(&mut self, name: &str, page: &str) {
        let title = self.outline(name).expect("a file with a text").title;
        self.ledger.has_a_page(name, page, &[]);
        self.ledger.taken.remove(page);
        if let Some((_, must)) = self.ledger.put_at.get_mut(page) {
            *must = false;
        }
        let stem = judge::stem(name).to_string();
        self.ledger
            .can_be_called(page, title.into_iter().chain([stem]));
        *(self.excused)
            .entry("a new file is the file of the page of its path")
            .or_default() += 1;
    }

    /// A person put the file of `other` over the one of `page`, and an open
    /// write of Holon put `page` back there (SLOTOFOTHERPAGE1987).
    fn page_stands_again(&mut self, page: &str, name: &str, other: &str) {
        let has_its_file = |file: &String| {
            file != name
                && !self.ledger.copies.contains(file)
                && self.page_at(file).as_deref() == Some(page)
        };
        let own = self.page_files().into_iter().find(has_its_file);
        let renamed = own.is_some();
        if let Some(own) = own {
            // It is a second file from now on.
            let in_own = view_lines(&self.outline(&own).unwrap().lines);
            let of_page = self.store_view().remove(page).unwrap_or_default();
            self.ledger.is_still_a_copy(page, &own, in_own, of_page);
            // Holon can take either of the two for the file of the page.
            planted_faults::fault!(
                "holon-file-sync::world-a-renamed-file-beside-a-late-write-is-never-the-file",
                self.ledger.twins.insert(own),
                false
            );
            let what = "Holon wrote a page over the file that a person exchanged with its own";
            *self.done.entry(what.into()).or_default() += 1;
        }
        let was_copy = self.ledger.stands_again(page, name, renamed);
        if was_copy {
            return;
        }
        match self.copy_of(other) {
            Some(copy) if self.store.mem.is_live(&EntityUri::block(other)) => {
                self.the_copy_stays(other, &copy, name);
            }
            Some(_) => self.copy_decides(other, name),
            None => self.off_the_path_of_a_page(other, name),
        }
    }

    /// Holon took the only file of `other` off the path `name`, not the person:
    /// the page gets a file again (OPENOVER1987).
    fn off_the_path_of_a_page(&mut self, other: &str, name: &str) {
        let of_other = |text: &str| {
            read_outline(text).is_ok_and(|outline| outline.page.as_deref() == Some(other))
        };
        let was_at = self.known.iter().filter(|(_, text)| of_other(text));
        let was_at = Vec::from_iter(was_at.map(|(name, _)| name.clone()));
        // A new file can come off before its page is in the store: its title is
        // its name.
        let title = (self.title(other)).unwrap_or_else(|| judge::stem(name).to_string());
        self.ledger
            .can_be_called(other, [ledger::file_name(&title).to_string()]);
        self.ledger.gone_paths.extend(was_at);
        let put_at = (judge::stem(name).to_string(), true);
        self.ledger.put_at.insert(other.into(), put_at);
        let what = "Holon took the file of a page off the path of another one";
        *self.done.entry(what.into()).or_default() += 1;
    }

    /// The copy has the text that Holon knew last of the file of the page.
    fn is_synced_text(&self, home: &str, copy: &str) -> bool {
        self.known.get(home).map(String::as_str) == self.disk.text(copy)
    }

    /// A copy that Holon did not decide about is older than the last write of
    /// this file. Holon can have read it: only a saved refusal is a decision.
    fn older_undecided_copy(&self, name: &str, page: &str) -> bool {
        let Some(copy) = self.copy_of(page).filter(|copy| copy != name) else {
            return false;
        };
        let (Some(copied), Some(now)) = (self.disk.shown(&copy), self.disk.shown(name)) else {
            return false;
        };
        let refused = (self.records.disk.files.iter())
            .any(|r| r.file.as_str() == copy && r.refusal.is_some());
        !refused
            && copied.text != now.text
            && copied.stamp.modified_ns < now.stamp.modified_ns
            && self.known.get(name).map(String::as_str) == Some(&*now.text)
    }

    /// The person takes this file away, by a deletion or with another file.
    fn replaced_by_its_copy(&mut self, copy: &str, home: &str) {
        let page = self.page_at(home);
        let copies = &self.ledger.copies;
        if page.is_none()
            || page != self.page_at(copy)
            || !copies.contains(copy)
            || copies.contains(home)
        {
            return;
        }
        let before = self.files_view();
        let mut after = before.clone();
        let text = after.remove(&copy_key(copy)).expect("the copy is a file");
        after.insert(page.unwrap(), text);
        if planted_faults::fault!(
            "holon-file-sync::judge-a-copy-put-over-the-file-of-its-page-keeps-its-words",
            after != before,
            false
        ) {
            *self.excused.entry(REPLACED_BY_COPY).or_default() += 1;
            self.ledger.did(Side::Outside, &before, &after);
        }
    }

    fn lose_file(&mut self, name: &str) {
        self.ledger.gone_paths.insert(name.into());
        self.freed = self.disk.inode_of(name);
        self.disk.placeholders.remove(name);
        let before = self.files_view();
        if self.ledger.new_files.contains(name) {
            let text = self.disk.text(name).expect("a file goes");
            if self.known.get(name).is_some_and(|known| known == text)
                && let Some(outline) = self.outline(name)
            {
                let words = words_in(text);
                self.read_and_gone.push((outline.page, words));
            }
            self.disk.remove(name);
            self.ledger.did(Side::Outside, &before, &self.files_view());
            self.ledger.new_files.remove(name);
            self.ledger.unreadable.remove(name);
            self.touched.push(path(name));
            return;
        }
        let page = self.page_at(name).unwrap();
        if self.older_undecided_copy(name, &page) {
            *self.done.entry(OLDER_COPY_LEFT.into()).or_default() += 1;
        }
        self.ledger.adopted.remove(name);
        let text = self.disk.text(name).unwrap().to_string();
        let words = words_in(&text);
        self.acts
            .push(format!("the file of {page} goes: {words:?}"));
        let title = text.lines().find_map(|line| line.strip_prefix("#+TITLE: "));
        let title = title.unwrap_or_default().to_string();
        self.lost.push((name.into(), text.clone()));
        if self.ledger.holon_deleted(&page)
            && !self.store.mem.is_live(&EntityUri::block(&page))
            && self.known_of_page.get(&page) != Some(&text)
        {
            *self.excused.entry(DELETED_UNREAD).or_default() += 1;
            self.went_unseen(DELETED_UNREAD, &text);
        } else {
            let mut known = (self.known_of_page.get(&page)).map_or(BTreeSet::new(), |t| words_in(t));
            // Holon knows what it wrote there without a read.
            known.extend(planted_faults::fault!(
                "holon-file-sync::judge-a-word-that-holon-wrote-went-unread",
                (self.known.get(name)).map_or(BTreeSet::new(), |t| words_in(t)),
                BTreeSet::new()
            ));
            let unread = Vec::from_iter(words_in(&text).difference(&known).cloned());
            if !unread.is_empty() {
                *self.excused.entry(UNREAD_WENT).or_default() += 1;
                self.went_unseen(UNREAD_WENT, &unread.join(" "));
                let mut above: Vec<OutlineLine> = Vec::new();
                for line in read_outline(&text).unwrap().lines {
                    above.retain(|a| a.depth < line.depth);
                    let edited = words_in(&line.text).iter().any(|word| unread.contains(word));
                    above.push(line);
                    if edited {
                        (self.edited_unread).extend(above.iter().filter_map(|a| a.id.clone()));
                    }
                }
            }
        }
        if self.writes_out.values().any(|of| **of == page) && !self.disk.closed.is_empty() {
            *self.done.entry(GONE_IN_A_WRITE.into()).or_default() += 1;
        }
        let mut before = before;
        let alone = (self.page_files().iter())
            .all(|file| file == name || self.page_at(file).as_ref() != Some(&page));
        if alone
            && self.ledger.unreadable.contains(name)
            && let Some((_, main)) = (self.left_paths.iter().rev())
                .find(|(_, text)| read_outline(text).unwrap().page.as_ref() == Some(&page))
        {
            // Holon could not write into this copy: the lines of the file that
            // went before it go now.
            let main = view_lines(&read_outline(main).unwrap().lines);
            let lines = before.get_mut(&page).unwrap();
            lines.retain(|line| line.id.is_none() || main.iter().all(|m| m.id != line.id));
            lines.extend(main);
        }
        let was_copy = self.ledger.copies.contains(name);
        match was_copy {
            true => {
                self.lost_copies.insert(name.into());
                self.left_paths.retain(|(path, _)| path != name);
            }
            false => {
                self.lost_copies.remove(name);
                self.left_paths.push((name.into(), text));
            }
        }
        self.disk.remove(name);
        self.read_as_free.remove(name);
        // The limit is only for the deletion beside that exchange.
        if !self.has_a_file(&page) {
            self.ledger.gone_after_exchange.remove(&page);
        }
        if !was_copy {
            let refused = self.refused_texts(&page, name);
            let lines = before.get(&page).map_or(&[][..], Vec::as_slice);
            self.ledger.went_beside_refused_copies(&page, lines, &refused);
        }
        self.gone_after_exchange(&page);
        let copy = self.copy_of(&page).filter(|_| !was_copy);
        self.ledger.unreadable.remove(name);
        match copy {
            Some(copy) if self.store.mem.is_live(&EntityUri::block(&page)) => {
                let after = self.without_unread(&page, &before);
                if after != before {
                    let what = "a text that Holon never read went with its file";
                    *self.excused.entry(what).or_default() += 1;
                    self.ledger.did(Side::Outside, &before, &after);
                }
                let of_copy = view_lines(&self.outline(&copy).unwrap().lines);
                (self.ledger).went_beside_copy(&page, &after[&page], &of_copy);
                self.the_copy_stays(&page, &copy, name);
            }
            copy => {
                self.ledger.did(Side::Outside, &before, &self.files_view());
                self.ledger.copies.remove(name);
                if !was_copy {
                    let shown = [&self.files_view(), &self.store_view()];
                    self.ledger.title_went(&title, Side::Outside, &shown);
                    if !(self.ledger.unreadable.is_empty() && self.ledger.hung_reads.is_empty()) {
                        self.ledger.gone_beside_unreadable.insert(page.clone());
                    }
                    let mut beside = &self.ledger.unreadable & &self.ledger.unreadable_at_rest;
                    beside
                        .retain(|f| !self.disk.placeholders.contains(f) && !self.disk.is_closed(f));
                    if !beside.is_empty() {
                        let went = self.ledger.went_beside.entry(page.clone()).or_default();
                        went.0 += 1;
                        went.1 = beside;
                    }
                    let is_line = self.ledger.as_lines.contains_key(&page);
                    // A take-in can have the line off its page at this moment.
                    let was_line = planted_faults::fault!(
                        "holon-file-sync::judge-a-word-in-the-old-file-of-a-line-that-is-away-was-read",
                        self.ledger.in_old_files.contains_key(&page),
                        false
                    );
                    if is_line && !self.known.contains_key(name) {
                        *self.excused.entry(judge::OLD_FILE_UNREAD).or_default() +=
                            self.ledger.came_and_went_unread(&page, &before[&page]);
                    }
                    if is_line || was_line {
                        let store = self.store_view();
                        let has = |view: &View| -> BTreeSet<String> {
                            let lines = view.values().flatten();
                            lines.flat_map(|l| word_list(&l.text)).collect()
                        };
                        let shown = &has(&View::from([(page.clone(), before[&page].clone())]))
                            - &has(&store);
                        (self.ledger.read_in_old_files).extend(&shown & &self.read_words);
                        let typed = &shown - &self.read_words;
                        self.ledger.went_unread.extend(planted_faults::fault!(
                            "holon-file-sync::judge-an-unread-word-stays-when-the-old-file-of-its-line-goes",
                            typed,
                            BTreeSet::new()
                        ));
                    }
                    if is_line {
                        self.ledger.old_files_off.insert(page.clone());
                    } else {
                        self.ledger.taken_lines.insert(page.clone(), before[&page].clone());
                        self.ledger.file_went(&page);
                        self.ledger.copy_stands_for_the_file(&page);
                        self.ledger.file_was_deleted(&page, &before[&page]);
                    }
                }
                if copy.is_some() {
                    self.copy_decides(&page, name);
                }
            }
        }
        self.touched.push(path(name));
    }

    /// The persons take all page files away. Their pages stay, but those of
    /// copies and of files that Holon can have not seen go as with one deletion.
    fn all_go(&mut self) -> Option<()> {
        let files = self.page_files();
        let ledger = &self.ledger;
        if files.is_empty() || !ledger.unreadable.is_empty() || !ledger.hung_reads.is_empty() {
            return None;
        }
        let (known, others): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| self.is_known(f));
        for name in others {
            self.lose_file(&name);
        }
        self.ledger
            .all_files_go(&self.files_view(), &self.store_view());
        for name in known {
            let text = self.disk.text(&name).unwrap().to_string();
            self.lost_copies.remove(&name);
            self.ledger.gone_paths.insert(name.clone());
            self.disk.remove(&name);
            self.touched.push(path(&name));
            self.lost.push((name, text));
        }
        Some(())
    }

    fn is_known(&self, name: &String) -> bool {
        let page = self.outline(name).unwrap().page;
        page.is_some_and(|page| self.known_pages.contains_key(&page))
            && !self.ledger.copies.contains(name)
    }

    /// No other page file is there: this one counts as all of them.
    fn is_the_last(&self, name: &str) -> bool {
        self.page_files() == [name]
            && self.is_known(&name.to_string())
            && self.ledger.hung_reads.is_empty()
    }

    fn pages_with_files(&self) -> BTreeMap<String, String> {
        let files = self.page_files().into_iter();
        files.filter_map(|f| Some((self.page_if_whole(&f)?, f))).collect()
    }

    /// The first part of a save can be no outline, and then it names no page.
    fn page_if_whole(&self, name: &str) -> Option<String> {
        let is_outline = (self.disk.text(name)).is_some_and(|text| read_outline(text).is_ok());
        is_outline.then(|| self.page_at(name)).flatten()
    }

    /// Which pages stay because no known file was left at some moment.
    fn count_all_went(&mut self) {
        let mut files = self.pages_with_files();
        // Holon cannot know which page a file with a new name has.
        let with_files = files.len();
        files.retain(|page, path| {
            !planted_faults::fault!(
                "holon-file-sync::judge-a-renamed-file-that-nobody-can-read-counts-as-there",
                self.ledger.unreadable.contains(path) && self.known_pages.get(page) != Some(path),
                false
            )
        });
        let hides_one = files.len() < with_files;
        let there = |page: &String, path: &String| {
            let own = || self.page_if_whole(path).is_none_or(|p| p == *page);
            files.contains_key(page)
                || self.disk.text(path).is_some() && !self.ledger.new_files.contains(path) && own()
        };
        let live = |page: &String| self.store.mem.is_live(&EntityUri::block(page));
        let away: Vec<(String, String)> = (self.known_pages.iter())
            .filter(|(page, path)| !there(page, path))
            .map(|(page, path)| (page.clone(), path.clone()))
            .collect();
        let was_none_left = self.none_left;
        self.none_left = away.len() == self.known_pages.len();
        for (page, path) in &files {
            let paths = self.paths_of.entry(page.clone()).or_default();
            paths.insert(path.clone());
        }
        if !self.none_left {
            self.went_first.extend(away.iter().map(|(page, _)| page.clone()));
        }
        self.went_first.retain(|page| !files.contains_key(page));
        // Without such a one, Holon deleted the others or each has a new file at
        // its path: nobody took all files away.
        let went_outside =
            (away.iter()).any(|(page, path)| live(page) && self.disk.text(path).is_none());
        let mut went = std::mem::take(&mut self.all_went);
        if self.none_left && went_outside {
            let lost = self.lost.iter();
            for (path, text) in lost.filter(|(path, _)| !self.lost_copies.contains(path)) {
                went.extend(read_outline(text).unwrap().page.map(|p| (p, path.clone())));
            }
        }
        went.retain(|page, _| live(page) && !files.contains_key(page));
        // An earlier file can be away when Holon takes the last known one off.
        self.none_left &= !went.is_empty()
            && planted_faults::fault!(
                "holon-file-sync::judge-none-is-left-when-holon-takes-the-last-file-off",
                was_none_left || went_outside,
                true
            );
        if self.none_left && hides_one {
            *(self.excused.entry(judge::UNREAD_UNDER_A_NEW_NAME)).or_default() += 1;
        }
        self.went_lately.extend(went.values().cloned());
        let paths = went.keys().filter_map(|page| self.paths_of.get(page));
        self.went_lately.extend(paths.flatten().cloned());
        let over = went.iter().filter(|(_, path)| self.disk.text(path).is_some());
        self.taken_over.extend(over.map(|(page, _)| page.clone()));
        self.taken_over.retain(|page| went.contains_key(page));
        self.ever_went.extend(went.keys().cloned());
        self.listed_went.retain(|page| went.contains_key(page));
        self.saved_went.retain(|page| went.contains_key(page));
        self.all_went = went;
    }

    /// Holon read the page at this path. While the page is deleted, a file that
    /// came after Holon saw none stays news.
    fn read_there(&mut self, name: &str, page: &str) {
        let lives = planted_faults::fault!(
            "holon-file-sync::judge-a-look-at-the-file-of-a-deleted-page-makes-it-old",
            self.store.mem.is_live(&EntityUri::block(page)),
            true
        );
        if lives
            && planted_faults::fault!(
                "holon-file-sync::the-judge-keeps-a-path-empty-that-holon-read-again",
                true,
                false
            )
        {
            self.seen_empty.remove(name);
        }
    }

    /// The text of the last sync of the page whose file is at this path. The
    /// file can have come from another path that Holon did not look at again.
    fn synced(&self, name: &str, page: &str) -> Option<&String> {
        if self.seen_empty.contains(name) {
            return None;
        }
        self.last_text(name, page)
    }

    /// The same, also when Holon saw since that the path is empty.
    fn last_text(&self, name: &str, page: &str) -> Option<&String> {
        let names_it = |text: &&String| read_outline(text).unwrap().page.as_deref() == Some(page);
        let at_path = self.known.get(name).filter(names_it);
        planted_faults::fault!(
            "holon-file-sync::the-judge-knows-a-renamed-file-only-at-its-old-path",
            at_path.or_else(|| self.known_of_page.get(page)),
            at_path
        )
    }

    /// Only the lines and words of the file that Holon read or that it has.
    fn without_unread(&self, page: &str, files: &View) -> View {
        let known = (self.known_of_page.get(page)).map_or(Vec::new(), |text| {
            view_lines(&read_outline(text).unwrap().lines)
        });
        let store = self.store_view().remove(page).unwrap_or_default();
        let has = Vec::from_iter(known.iter().chain(&store));
        let words = BTreeSet::from_iter(has.iter().flat_map(|l| word_list(&l.text)));
        let mut files = files.clone();
        let lines = files.get_mut(page).unwrap();
        lines.retain(|line| match &line.id {
            Some(_) => has.iter().any(|l| l.id == line.id),
            None => word_list(&line.text).iter().all(|w| words.contains(w)),
        });
        for line in lines {
            let mut text = word_list(&line.text);
            text.retain(|w| words.contains(w));
            line.text = text.join(" ");
        }
        files
    }

    /// A file as it was stands at its free path again. Another file of its page
    /// would make it a copy.
    fn bring_back(&mut self, name: &str, text: &str) -> Option<()> {
        let page = read_outline(text).unwrap().page?;
        let has_page = |f: &String| self.page_at(f).as_ref() == Some(&page);
        if self.disk.text(name).is_some()
            || self.disk.is_closed(name)
            || self.page_files().iter().any(has_page)
        {
            return None;
        }
        let before = self.files_view();
        self.disk.create(name, text);
        self.ledger.is_there_again(text);
        if self.told_alive.contains(&page)
            && self.read_as_free.contains(name)
            && self.ledger.holon_deleted(&page)
            && planted_faults::fault!(
                "holon-file-sync::judge-a-page-that-was-told-alive-is-still-deleted-in-holon",
                true,
                false
            )
        {
            self.ledger.went_after_its_notice(&page);
        }
        let after = self.files_view();
        let job = self.writes_out.iter().find(|(_, of)| **of == page);
        let known = self.known_of_page.get(&page).map(String::as_str);
        let job = match self.is_open_at_another_name(&page, name) {
            true => Some(None),
            false => job.map(|(id, _)| Some(*id)),
        };
        if let Some(job) = job
            && self.ledger.holon_deleted(&page)
            && known == Some(text)
        {
            (self.back_in_job).insert(name.into(), (job, page.clone(), text.into()));
        }
        self.ledger.taken.remove(&page);
        self.ledger.back.insert(page.clone(), name.into());
        self.ledger.files_that_came.insert(page.clone());
        let store = self.store_view();
        // OLDFILEBACK1987, for each line. A page that went lives again with all
        // its lines in a file with another text, and in one that comes after
        // Holon saw that the old one is gone.
        let known = match store.contains_key(&page) {
            true => self.known_of_page.get(&page),
            false => self.synced(name, &page).filter(|known| *known == text),
        };
        let known = known.map_or(Vec::new(), |known| {
            view_lines(&read_outline(known).unwrap().lines)
        });
        let last = (self.known_of_page.get(&page)).or_else(|| self.known.get(name));
        let last = last.map_or(Vec::new(), |last| {
            view_lines(&read_outline(last).unwrap().lines)
        });
        let undone = self.ledger.undone_in(&after[&page]).len() as u64;
        *self.excused.entry(UNDONE_IN_A_FILE_BACK).or_default() += undone;
        let away = self.ledger.moved_off(&page, &after, &last);
        let stay_away = self.ledger.put_back(&page, &before, &after, &known);
        let mut lost = self.lost.iter().rev();
        let of_page = |t: &&(String, String)| {
            read_outline(&t.1).unwrap().page.as_deref() == Some(page.as_str())
        };
        let as_it_went = lost.find(of_page).is_some_and(|(_, last)| last == text);
        let is_older = planted_faults::fault!(
            "holon-file-sync::judge-the-text-that-went-is-an-older-one",
            !as_it_went,
            true
        );
        if store.contains_key(&page) && is_older {
            *self.excused.entry(OLDER_AT_A_FREE_PATH).or_default() += planted_faults::fault!(
                "holon-file-sync::judge-an-older-text-at-a-free-path-keeps-the-words",
                self.ledger.older_text_comes_back(&page, &last, &after[&page]),
                0
            );
        }
        *self.excused.entry("BACKBESIDEMOVED1987").or_default() += away.len() as u64;
        self.ledger.stay_moved(&page, away);
        *self.excused.entry(OLD_FILE_BACK).or_default() += stay_away;
        if stay_away > 0 && !store.contains_key(&page) {
            self.went_unseen(OLD_FILE_BACK, text);
        }
        if stay_away > 0 && self.free_not_saved.remove(name) {
            *self.excused.entry(BACK_AFTER_STOP).or_default() += 1;
        }
        if let Some(stored) = store.get(&page)
            && as_it_went
        {
            let out = (self.ledger).taken_out_before(&page, &after[&page], &known, stored);
            *self.excused.entry(ledger::TAKEN_OUT_BEFORE).or_default() += out;
        }
        if store.get(&page).is_some_and(|lines| *lines != after[&page]) {
            self.ledger.shows_an_old_text(&page);
        }
        self.touched.push(path(name));
        Some(())
    }

    /// The saved record still has the page, but not in a file at `name`, and
    /// Holon did not read that the file went from there.
    fn is_open_at_another_name(&self, page: &str, name: &str) -> bool {
        let saved = &self.records.disk;
        let mut rows = saved.files.iter().filter(|r| r.page.id() == page).peekable();
        let has_row = rows.peek().is_some();
        let open = !rows.any(|r| r.file.as_str() == name)
            && (has_row || saved.no_file.iter().any(|n| n.page.id() == page));
        planted_faults::fault!(
            "holon-file-sync::judge-a-file-back-at-another-name-is-new",
            open && !self.read_as_free.contains(name),
            false
        )
    }

    /// RENAMEDTOFREEPATH1987: for Holon the file came back or got a new name. The
    /// page goes, or it lives with its notice.
    fn free_path_ends(&mut self) {
        let store = self.store_view();
        let files = self.files_view();
        for page in std::mem::take(&mut self.to_a_free_path) {
            let notice = self.stands.iter().find(|n| {
                n.what == What::Overruled(Overruled::Life)
                    && matches!(&n.about, About::Line(line) if line.id() == page)
            });
            let told = notice.is_some();
            // The notice came before the end that gives its reason. A second one
            // stays without a reason.
            let early = notice.map(came_without_a_reason);
            if planted_faults::fault!(
                "holon-file-sync::judge-a-page-at-a-free-path-stays-deleted",
                told
                    && self.ledger.holon_deleted(&page)
                    && store.contains_key(&page)
                    && files.contains_key(&page),
                false
            ) {
                let mut before = files.clone();
                before.remove(&page);
                self.ledger.put_back(&page, &before, &files, &[]);
                *self.excused.entry(TO_A_FREE_PATH).or_default() += 1;
                let at = (self.without_reason.iter()).position(|(_, why)| Some(why) == early.as_ref());
                if let Some(at) = at
                    && planted_faults::fault!(
                        "holon-file-sync::judge-the-notice-of-a-page-at-a-free-path-came-without-a-reason",
                        true,
                        false
                    )
                {
                    self.without_reason.remove(at);
                }
                self.at_a_free_path.insert(page);
            }
        }
    }

    /// OLDFILEBACK1987: the removal that ran as this file came back took it off,
    /// and the file had the text of the last sync.
    fn old_file_went(&mut self, name: &str, off: &str) {
        let Some((id, page, came)) = self.back_in_job.remove(name) else {
            return;
        };
        let Some(id) = id else {
            if came == off {
                self.ledger.goes_with_its_page(&page);
                *self.excused.entry(BACK_AT_ANOTHER_NAME).or_default() += 1;
                self.went_unseen(BACK_AT_ANOTHER_NAME, off);
            }
            return;
        };
        if !self.writes_out.contains_key(&id) {
            return;
        }
        if came == off {
            self.ledger.goes_with_its_page(&page);
            *self.excused.entry(BACK_IN_THE_REMOVAL).or_default() += 1;
            self.went_unseen(BACK_IN_THE_REMOVAL, off);
        } else {
            // Its words stay wanted: they are owed in a kept copy.
            let lines = read_outline(off).unwrap().lines;
            let ids = view_lines(&lines).into_iter().filter_map(|line| line.id);
            (self.went_unseen.entry(EDITED_BACK_IN_THE_REMOVAL).or_default())
                .extend(ids.chain([page]));
        }
    }

    fn old_file_of_a_line_went(&mut self, off: &str) {
        let Some(page) = read_outline(off).ok().and_then(|outline| outline.page) else {
            return;
        };
        let (mem, id) = (&self.store.mem, EntityUri::block(&page));
        let on = (mem.blocks.get(&id).filter(|b| !b.is_page())).and_then(|_| mem.page_of(&id));
        let on = on.map(|on| on.id().to_string());
        if on.is_some()
            && let Some(copy) = self.copy_of(&page)
            && let Some(title) = mem.blocks.get(&id).map(|line| line.title())
            && title != judge::stem(&copy)
        {
            (self.ledger.named_by_a_copy.entry(page.clone()).or_default()).insert(title);
        }
        if let (Some(on), Some(copy)) = (on, self.copy_of(&page))
            && self.disk.text(&copy) != Some(off)
            && planted_faults::fault!(
                "holon-file-sync::judge-a-word-in-a-copy-of-a-line-stays-in-the-copy",
                true,
                false
            )
        {
            self.ledger.the_copy_of_a_line_is_left(&on, &copy);
            *self.done.entry(COPY_OF_A_LINE.into()).or_default() += 1;
        }
    }

    fn went_unseen(&mut self, why: &'static str, text: &str) {
        (self.went_unseen.entry(why).or_default()).extend(words_in(text));
    }

    fn checkout(&mut self, come: bool) -> Option<()> {
        let mut did = None;
        for n in 1..=6 {
            let page = format!("m{n}");
            let name = format!("m/{page}.outline");
            did = match come {
                false => (self.disk.text(&name).is_some()).then(|| self.lose_file(&name)),
                true => match self.lost.iter().rfind(|(path, _)| *path == name).cloned() {
                    Some((_, text)) => self.bring_back(&name, &text),
                    None => self.new_file(&name, Some(&page)),
                },
            }
            .or(did);
        }
        did
    }

    /// The copy of the page that is on the disk.
    fn copy_of(&self, page: &str) -> Option<String> {
        let of_page = |copy: &&String| self.page_at(copy).as_deref() == Some(page);
        self.ledger.copies.iter().find(of_page).cloned()
    }

    fn copies_of_pages_that_are_back(&mut self) {
        for copy in Vec::from_iter(self.ledger.decided.keys().cloned()) {
            let Some(page) = self.disk.text(&copy).and_then(|_| self.page_at(&copy)) else {
                continue;
            };
            let home = |name: &String| *name != copy && self.page_at(name).as_ref() == Some(&page);
            if self.store.saved.is_live(&EntityUri::block(&page))
                && self.page_files().iter().any(home)
            {
                self.ledger.is_a_copy_again(&page, &copy);
            }
        }
    }

    /// Only the copy is left of a live page. A word of the last sync that Holon
    /// has no more is an edit in Holon, and the copy does not take it back.
    fn the_copy_stays(&mut self, page: &str, copy: &str, home: &str) {
        let synced = (self.known_of_page.get(page)).map_or(BTreeSet::new(), |t| words_in(t));
        let store = self.store_view();
        let in_store = tokens(&store);
        let renamed = self.is_synced_text(home, copy);
        let replaced = self.ledger.words_only_in(copy, |word| {
            synced.contains(word) && !in_store.contains_key(word)
        });
        (self.ledger).only_the_copy_is_left(page, copy, renamed.then_some(&store));
        planted_faults::fault!(
            "holon-file-sync::judge-the-last-copy-brings-a-replaced-word-back",
            {
                *self.excused.entry(REPLACED_IN_COPY).or_default() += replaced.len() as u64;
                self.ledger.stay_replaced(&replaced);
            },
            ()
        );
    }

    /// The page was deleted in Holon and its file goes: a copy with the text of
    /// the last sync goes, too, and another one brings the page back.
    fn copy_decides(&mut self, page: &str, home: &str) {
        let copy = self.copy_of(page).expect("a copy of the page");
        let goes = self.disk.text(&copy) == self.last_text(home, page).map(String::as_str);
        self.ledger.the_copy_decides(page, &copy, goes);
    }

    /// COPYOFDELETED1987: the person took the own words out of the copy again,
    /// before Holon read them.
    fn decides_again(&mut self, copy: &str, text: &str) {
        let Some(page) = self.page_at(copy) else {
            return;
        };
        if !self.ledger.decided.contains_key(copy)
            || self.store.mem.is_live(&EntityUri::block(&page))
        {
            return;
        }
        let shows_the_last_sync = planted_faults::fault!(
            "holon-file-sync::judge-each-edit-of-a-copy-ends-its-deleted-page",
            self.last_text(copy, &page).map(String::as_str) == Some(text),
            true
        );
        if planted_faults::fault!(
            "holon-file-sync::judge-a-copy-decides-only-once-about-its-deleted-page",
            shows_the_last_sync,
            false
        ) {
            self.ledger.is_a_copy_again(&page, copy);
            self.ledger.the_copy_decides(&page, copy, true);
            *self.excused.entry(COPY_OF_DELETED).or_default() += 1;
        }
    }

    /// The page that Holon deleted lives in the copy that decided, and Holon
    /// refuses its old file: from this rest on, that file is the copy.
    fn refused_beside_its_twin(&mut self, notices: &[Notice]) {
        if !self.ledger.unreadable.is_empty() {
            return;
        }
        for notice in notices {
            let (About::File(file), What::Refused(Cause::SecondFile { home })) =
                (&notice.about, &notice.what)
            else {
                continue;
            };
            let file = file.as_str();
            let Some(page) = self.page_at(file) else {
                continue;
            };
            if self.ledger.copies.contains(file)
                || !self.ledger.decided.contains_key(home.as_str())
                || self.page_at(home.as_str()).as_ref() != Some(&page)
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-page-in-two-files-has-its-lines-two-times",
                    false,
                    true
                )
            {
                continue;
            }
            let lines = view_lines(&self.outline(file).unwrap().lines);
            let of_page = self.store_view().remove(&page).unwrap_or_default();
            self.ledger.is_still_a_copy(&page, file, lines, of_page);
        }
    }

    fn delete_page(&mut self, page: &str) -> Option<()> {
        let id = EntityUri::block(page);
        if !self.store.mem.is_live(&id) {
            return None;
        }
        let lines = self.store_view().remove(page).unwrap_or_default();
        let older = (self.records.disk.files.iter())
            .filter(|r| r.page == id)
            .any(|r| lacks_known(r.store.as_ref(), &self.store.mem));
        self.holon(&[BlockWrite::Delete(id)])?;
        if older {
            let ids = lines.iter().filter_map(|l| l.id.clone());
            let ids = ids.chain([page.to_string()]);
            self.ledger.deleted_in_an_older_store.extend(ids);
        }
        self.deleted.insert(page.into(), lines);
        self.ledger.deleted_in_holon(page);
        self.told_alive.remove(page);
        // A program wrote the file at a path that Holon saw free, so the deletion
        // meets a file that Holon did not read there.
        let at_a_free_path = (self.page_files().iter()).any(|name| {
            self.seen_empty.contains(name) && self.page_at(name).as_deref() == Some(page)
        });
        if planted_faults::fault!(
            "holon-file-sync::judge-a-page-deleted-beside-its-file-at-a-free-path-always-goes",
            at_a_free_path,
            false
        ) {
            self.to_a_free_path.insert(page.into());
        }
        let is_home = |name: &String| {
            !self.ledger.copies.contains(name) && self.page_at(name).as_deref() == Some(page)
        };
        if let Some(copy) = self.copy_of(page) {
            match self.page_files().into_iter().find(is_home) {
                Some(home) => {
                    if self.disk.text(&home) == self.synced(&home, page).map(String::as_str) {
                        self.copy_decides(page, &home);
                    }
                }
                None => {
                    // Holon has the copy as the file of the page.
                    let has_it = (self.record_of(&copy, &Some(page.to_string())))
                        .is_some_and(|r| !matches!(r.base, Base::None));
                    if planted_faults::fault!(
                        "holon-file-sync::judge-a-copy-that-became-the-file-of-its-page-stays-a-copy",
                        has_it,
                        false
                    ) {
                        self.copy_decides(page, &copy);
                        *self.excused.entry(COPY_IS_THE_FILE).or_default() += 1;
                    }
                }
            }
        }
        Some(())
    }

    /// All at one moment; no target is there.
    /// Before a new name of a file or a new page of Holon.
    fn forget_what_is_done(&mut self) {
        let waits =
            !self.free_calls().is_empty() || !self.touched.is_empty() || !self.told.is_empty();
        if !waits && self.files_view() == self.store_view() {
            self.renamed_files.clear();
            self.new_pages.clear();
        }
    }

    fn note_made_in_a_rename(&mut self) {
        for (page, above) in &self.new_pages {
            for (_, folders) in self.renamed_files.iter().filter(|(renamed, _)| renamed == above) {
                let of_page = self.made_in_a_rename.entry(page.clone()).or_default();
                of_page.extend(folders.iter().cloned());
            }
        }
    }

    fn rename(&mut self, paths: &[(String, String)]) {
        self.forget_what_is_done();
        for (old, new) in paths {
            if let Some(page) = self.outline(old).unwrap().page
                && self.seen_empty.contains(new)
                && self.ledger.holon_deleted(&page)
                && self.disk.text(old) == self.last_text(old, &page).map(String::as_str)
            {
                self.to_a_free_path.insert(page);
            }
        }
        for (old, new) in paths {
            if let Some(page) = self.outline(old).unwrap().page {
                let folders = [old, new].map(|path| judge::folder_of_pages_below(path));
                self.renamed_files.push((page, folders));
            }
        }
        self.note_made_in_a_rename();
        // Holon cannot know that a file without an id has only another name.
        for (old, _) in paths {
            if self.outline(old).unwrap().page.is_none() {
                self.ledger.gone_paths.insert(old.clone());
                self.ledger.renamed_without_id.insert(old.clone());
                let made = self.ledger.adopted.get(old).cloned();
                let typed = made.filter(|page| self.ledger.holon_changed(page));
                let typed = planted_faults::fault!(
                    "holon-file-sync::judge-a-page-with-a-typed-word-goes-with-the-name-of-its-file",
                    typed,
                    None
                );
                self.ledger.renamed_before_ids.extend(typed);
            }
        }
        let twins = self.new_twins(paths);
        let looked_at = twins.iter().filter(|copy| {
            self.known.contains_key(*copy) && paths.iter().all(|(old, _)| old != *copy)
        });
        *self.excused.entry(judge::LOOKED_AT_COPY).or_default() += looked_at.count() as u64;
        self.ledger.twins.extend(twins);
        let inodes: Vec<_> = paths
            .iter()
            .map(|(old, _)| self.disk.names.remove(old).unwrap())
            .collect();
        for ((old, new), inode) in paths.iter().zip(inodes) {
            let was = self.disk.names.insert(new.clone(), inode);
            if self.seen_empty.remove(old) {
                self.seen_empty.insert(new.clone());
            }
            if self.disk.placeholders.remove(old) {
                self.disk.placeholders.insert(new.clone());
            }
            assert!(was.is_none(), "{new} is there");
            self.touched.extend([path(old), path(new)]);
        }
        self.ledger.renamed(paths);
        for (_, new) in paths {
            if let Some(page) = self.outline(new).unwrap().page
                && self.known.get(new).and_then(|text| page_in(text)).as_ref() != Some(&page)
            {
                self.unseen_names.insert((new.clone(), page));
            }
        }
        for (old, new) in paths {
            self.ledger.over_another.remove(old);
            let was = self.page_that_was_at(new);
            if self.page_at(new).is_some_and(|page| was.is_some_and(|was| was != page)) {
                self.ledger.over_another.insert(new.clone());
            }
        }
        self.either = std::mem::take(&mut self.either)
            .into_iter()
            .map(|(name, lost)| {
                let new = paths.iter().find(|(old, _)| *old == name);
                (new.map_or(name, |(_, new)| new.clone()), lost)
            })
            .collect();
        for (_, new) in paths {
            if self.outline(new).unwrap().page.is_none()
                && let Some(page) = self.page_that_was_at(new)
            {
                self.stands_for(new, &page);
            }
        }
        for (_, new) in paths {
            if !self.ledger.copies.contains(new)
                && let Some(page) = self.page_at(new)
            {
                self.ledger.copy_stands_for_the_file(&page);
            }
        }
        for (old, new) in paths {
            if judge::stem(old) != judge::stem(new) && !self.ledger.copies.contains(new) {
                if let Some(page) = self.page_at(new) {
                    self.names_lost.remove(&page);
                    let title = self.outline(new).unwrap().title.filter(|_| !is_org());
                    let shown = title.unwrap_or_else(|| judge::stem(old).into());
                    self.ledger.file_showed(&page, &shown);
                    self.ledger.named(&page, Side::Outside, judge::stem(new));
                }
            }
        }
    }

    /// The copies that Holon can take for the file of the page after this
    /// rename: no take-in had the copy, or the copy gets the path of the file.
    fn new_twins(&self, paths: &[(String, String)]) -> Vec<String> {
        let new = |old: &String| paths.iter().find(|(path, _)| path == old).map(|(_, n)| n);
        let files = self.page_files();
        let is_twin = |copy: &&String| {
            let same = |f: &&String| {
                !self.ledger.copies.contains(*f) && self.disk.text(f) == self.disk.text(copy)
            };
            let home = files.iter().find(same);
            let mut rows = self.records.disk.files.iter();
            let has_record = rows.any(|row| row.file.as_str() == copy.as_str());
            let was_taken_in = self.known.contains_key(*copy)
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-look-at-a-copy-is-a-take-in",
                    has_record,
                    true
                );
            home.is_some_and(|home| {
                (new(home).is_some() && !was_taken_in) || new(copy) == Some(home)
            })
        };
        self.ledger.copies.iter().filter(is_twin).cloned().collect()
    }

    /// `None`: a page below a line forbids it, and nothing changed.
    fn holon(&mut self, writes: &[BlockWrite]) -> Option<()> {
        // Else the page of a new file counts as one that a person knew.
        if planted_faults::fault!(
            "holon-file-sync::judge-a-word-typed-in-a-carry-hides-the-page-of-a-new-file",
            true,
            false
        ) {
            let new_files = self.ledger.new_files.len();
            self.adopt();
            self.met([(TYPED_BESIDE_A_NEW_PAGE, self.ledger.new_files.len() < new_files)]);
        }
        let before = self.store_view();
        let unsaved = self.landed_without_a_record(&before);
        match self.store.change(&[], writes) {
            Applied::Done(_) => {}
            Applied::Never(StoreRefusal::PageBelow { .. } | StoreRefusal::Cycle(_)) => return None,
            end => panic!("{writes:?} ends {end:?}"),
        }
        for write in writes {
            if let BlockWrite::Delete(line) = write
                && let Some(gone) = self.store.mem.deletions.get(line)
                && let Some(page) = self.store.mem.page_of(&gone[0].place.parent)
            {
                self.user_deletions.insert(line.clone(), gone.clone());
                self.unseen_deletions.insert(line.clone(), page);
            }
        }
        let after = self.store_view();
        self.ledger.holon_changed_landed_lines(unsaved, &after);
        self.acted(&before, &after);
        self.ledger.did(Side::Holon, &before, &after);
        let files = self.files_view();
        self.ledger.pastes_changed(&files, &before, &after);
        self.places_give_paths();
        self.told.append(&mut self.store.told);
        self.ledger.as_lines = self.pages_as_lines();
        let back = self.ledger.back_where_the_file_went(&self.store_view());
        if back > 0 {
            let what = "Holon carried lines of a deleted file off and back";
            *self.excused.entry(what).or_default() += back;
        }
        self.pasted_below_themselves();
        Some(())
    }

    /// See [`Ledger::pasted_below_itself`]: here Holon put the page below a line
    /// that a person had pasted into its file.
    fn pasted_below_themselves(&mut self) {
        let files = self.files_view().into_iter();
        for (page, lines) in files.filter(|(key, _)| ledger::is_page(key)) {
            let page = EntityUri::block(&page);
            if !self.store.mem.is_live(&page) {
                continue;
            }
            let above = self.store.mem.above(&page);
            let ids = lines.into_iter().filter_map(|l| l.id);
            let below = ids.filter(|id| above.iter().any(|b| b.id == EntityUri::block(id)));
            let below: Vec<_> = below.filter(|id| self.ledger.moved_in_a_file(id)).collect();
            self.ledger.pasted_below_itself.extend(below);
        }
    }

    /// See [`Ledger::as_lines`].
    fn pages_as_lines(&self) -> BTreeMap<String, (String, String)> {
        let mem = &self.store.mem;
        let files = self.page_files().into_iter().filter(|name| {
            !self.ledger.copies.contains(name) && !self.ledger.new_files.contains(name)
        });
        let as_line = |page: String| {
            let id = EntityUri::block(&page);
            let block = mem.blocks.get(&id).filter(|b| !b.is_page())?;
            let on = mem.page_of(&id)?.id().to_string();
            Some((page, (on, shown_text(block))))
        };
        files
            .filter_map(|name| self.page_at(&name))
            .filter_map(as_line)
            .collect()
    }

    fn to_line(&mut self, page: &str, to: &str, at: usize) -> Option<()> {
        let [id, on] = [page, to].map(EntityUri::block);
        let is_page = |id: &EntityUri| self.store.mem.blocks.get(id).is_some_and(Block::is_page);
        if page == to || !is_page(&id) || !is_page(&on) {
            return None;
        }
        let place = self.place_behind(&on, &[], at);
        let writes = [
            BlockWrite::Move {
                block: id.clone(),
                place,
            },
            BlockWrite::SetField {
                block: id.clone(),
                field: BlockWriteField::Tags,
                value: None,
            },
        ];
        if self.ledger.changed_in_a_file(page) {
            *self.done.entry("ToLine beside an open edit".into()).or_default() += 1;
        }
        let off = self.ledger.off_in_the_file(page, &self.store_view());
        let title = self.title(page);
        self.holon(&writes)?;
        if let Some(title) = title {
            self.ledger.becomes_a_line(page, &title);
        }
        self.ledger.goes_with(page, to, &off);
        if self.ledger.taken.remove(page) {
            self.ledger.old_files_off.insert(page.into());
        }
        self.under.remove(&id);
        self.under_now();
        Some(())
    }

    /// The line with this id, or line `at` of this page, when it is a text.
    fn text_line(&self, page: &str, at: usize) -> Option<&Block> {
        let id = EntityUri::block(page);
        let block = self.store.mem.blocks.get(&id)?;
        let line = match block.is_page() {
            false => block,
            true => {
                let lines = page_lines(&self.store, &id);
                &self.store.mem.blocks[&lines.get(at % lines.len().max(1))?.block.id]
            }
        };
        (line.content_type == ContentType::Text).then_some(line)
    }

    fn to_page(&mut self, page: &str, at: usize) -> Option<()> {
        let line = self.text_line(page, at)?.id.clone();
        let from = self.store.mem.page_of(&line)?;
        let off = self.ledger.off_in_the_file(from.id(), &self.store_view());
        self.forget_what_is_done();
        self.new_pages.push((line.id().to_string(), from.id().to_string()));
        self.note_made_in_a_rename();
        let mut files = self.page_files();
        files.retain(|f| self.page_at(f).as_deref() == Some(line.id()));
        self.ledger.stood_before_the_page.extend(files);
        self.holon(&[BlockWrite::SetField {
            block: line.clone(),
            field: BlockWriteField::Tags,
            value: Some(page_tag()),
        }])?;
        self.ledger.goes_with(from.id(), line.id(), &off);
        self.ledger.made_a_page(line.id(), from.id());
        self.under_now();
        Some(())
    }

    /// The changes of `convert_block_to_page`, in its order. LEFT OUT: a line
    /// with marks, and a title that a page there has already.
    fn turn_to_page(&mut self, page: &str, at: usize, between: usize) -> Option<()> {
        let line = self.text_line(page, at)?.clone();
        let title = line.content.trim().to_string();
        let from = EntityUri::block(self.store.mem.page_of(&line.id)?.id());
        let mem = &self.store.mem;
        let beside = mem.children.get(&from).cloned().unwrap_or_default();
        let has_title = |id: &EntityUri| mem.blocks[id].is_page() && mem.blocks[id].content == title;
        if title.is_empty() || line.marks.is_some() || beside.iter().any(has_title) {
            return None;
        }
        let below = mem.children.get(&line.id).cloned().unwrap_or_default();
        let were: Vec<_> = below.into_iter().map(|id| (id.clone(), mem.place_of(&id))).collect();
        let place = Place {
            parent: from.clone(),
            after: beside.last().cloned(),
        };
        let (mut create, outline) = self.page_with(&title, &[], place);
        let [BlockWrite::Create { block, .. }] = &mut create[..] else {
            unreachable!("a page without a line is one block");
        };
        block.block.properties.remove("title");
        let page = EntityUri::block(&outline.page.unwrap());
        let mut next: VecDeque<_> = create.into_iter().map(Part::Write).collect();
        let mut after = None;
        for (id, _) in &were {
            let parent = page.clone();
            next.push_back(Part::Write(BlockWrite::Move {
                block: id.clone(),
                place: Place { parent, after },
            }));
            after = Some(id.clone());
        }
        // The outline of the test has no link.
        let link = is_org().then(|| {
            let mark = InlineMark::Link {
                target: EntityRef::from_uri(&page),
                label: title.clone(),
            };
            let start = line.content.chars().take_while(|c| c.is_whitespace()).count();
            let span = MarkSpan::new(start, start + title.chars().count(), mark);
            Value::String(holon_api::marks_to_json(&[span]))
        });
        next.extend(link.clone().map(|link| Part::Write(marks(&line.id, Some(link)))));
        if self.ledger.changed_in_a_file(from.id()) {
            *self.done.entry("TurnToPage beside an open edit".into()).or_default() += 1;
        }
        if were.len() > 1 {
            *self.done.entry("TurnToPage of a line with two below it".into()).or_default() += 1;
        }
        self.forget_what_is_done();
        self.new_pages.push((page.id().to_string(), from.id().to_string()));
        self.note_made_in_a_rename();
        self.under.insert(page.clone(), vec![from]);
        self.begin(next, between, Some(Turned { line: line.id, page, text: line.content, link, were }));
        Some(())
    }

    /// Holon drops an undo when a value that it goes back from has changed.
    fn undo_turn(&mut self, between: usize) -> Option<()> {
        let turned = self.turned.take()?;
        let mem = &self.store.mem;
        let as_made = |id: &EntityUri| mem.blocks.get(id).filter(|_| mem.is_live(id));
        let page = as_made(&turned.page).filter(|p| p.is_page())?;
        as_made(&turned.line)?;
        let is_there = |id| as_made(id).is_some_and(|child| child.parent_id == page.id);
        if !turned.were.iter().all(|(id, _)| is_there(id)) {
            return None;
        }
        let mut next = VecDeque::new();
        next.extend(turned.link.map(|_| Part::Write(marks(&turned.line, None))));
        // The product looks at no newer text of the line first.
        next.push_back(Part::Write(BlockWrite::SetField {
            block: turned.line,
            field: BlockWriteField::Content,
            value: Some(Value::String(turned.text)),
        }));
        for (block, place) in turned.were {
            next.push_back(Part::Write(BlockWrite::Move { block, place }));
        }
        next.push_back(Part::DeleteLeaf(turned.page));
        self.begin(next, between, None);
        Some(())
    }

    fn begin(&mut self, next: VecDeque<Part>, between: usize, makes: Option<Turned>) {
        self.turned = None;
        self.parts = Some(Parts {
            next,
            between,
            wait: 0,
            makes,
        });
        self.next_part();
    }

    /// One call or event goes by for the operation that is not done yet.
    fn next_part(&mut self) {
        while let Some(parts) = &mut self.parts {
            if parts.wait > 0 {
                parts.wait -= 1;
                return;
            }
            parts.wait = parts.between;
            let Some(part) = parts.next.pop_front() else {
                self.turned = self.parts.take().and_then(|parts| parts.makes);
                return;
            };
            if self.do_part(part).is_none() {
                *self.done.entry("an operation stopped half way".into()).or_default() += 1;
                self.parts = None;
            }
        }
    }

    fn all_parts(&mut self) {
        if let Some(parts) = &mut self.parts {
            (parts.between, parts.wait) = (0, 0);
        }
        self.next_part();
    }

    /// `None`: the store refuses it, and Holon makes no more of the changes.
    fn do_part(&mut self, part: Part) -> Option<()> {
        self.trace.push(format!("{:?} PART {part:?}", self.now.awake));
        let mem = &self.store.mem;
        match &part {
            Part::DeleteLeaf(page) => {
                let below = mem.children.get(page).map_or(0, |c| c.len());
                let page = page.clone();
                if below > 0 {
                    return None;
                }
                self.delete_page(page.id())?;
                self.under.remove(&page);
            }
            Part::Write(BlockWrite::Move { block, place }) => {
                let after = place.after.as_ref();
                let beside = |id: &EntityUri| {
                    mem.is_live(id) && mem.blocks[id].parent_id == place.parent
                };
                if !mem.is_live(block) || !mem.is_live(&place.parent) || !after.is_none_or(beside) {
                    return None;
                }
                let (block, parent) = (block.clone(), place.parent.clone());
                let [from, to] = [mem.page_of(&block)?, mem.page_of(&parent)?];
                let off = self.ledger.off_in_the_file(from.id(), &self.store_view());
                let Part::Write(write) = part else { unreachable!() };
                self.holon(&[write])?;
                self.ledger.goes_with(from.id(), to.id(), &off);
                if let Some(above) = self.under.get_mut(&block) {
                    *above = vec![parent];
                }
            }
            Part::Write(BlockWrite::SetField { block, field, value }) => {
                let line = mem.blocks.get(block).filter(|_| mem.is_live(block))?;
                if *field == BlockWriteField::Marks
                    && let Some(Value::String(json)) = value
                {
                    let end = line.content.chars().count();
                    let marks = holon_api::marks_from_json(json).expect("marks as JSON");
                    if marks.iter().any(|mark| mark.end > end) {
                        return None;
                    }
                }
                let Part::Write(write) = part else { unreachable!() };
                self.holon(&[write])?;
            }
            Part::Write(_) => {
                let Part::Write(write) = part else { unreachable!() };
                self.holon(&[write])?;
            }
        }
        self.under_now();
        Some(())
    }

    fn give_title(&mut self, name: &str, title: &str) -> Option<()> {
        let mut outline = self.can_read(name)?;
        let page = outline.page.clone()?;
        let old = outline.title.replace(title.into())?;
        if is_org() {
            let text = self.disk.text(name).unwrap();
            let [was, is] = [&old, title].map(|t| format!("#+TITLE: {t}\n"));
            assert!(text.contains(&was), "{text:?} has no title {old}");
            let text = text.replacen(&was, &is, 1);
            self.disk.write_in_place(name, &text);
            self.touched.push(path(name));
        } else {
            self.save(name, &outline);
        }
        self.ledger.named(&page, Side::Outside, title);
        self.ledger.typed_titles.insert(page.clone(), title.into());
        if let Some((on, _)) = self.ledger.as_lines.get(&page).cloned() {
            self.ledger.both_left(&on);
        }
        Some(())
    }

    /// A person changed what one side shows from `old` to `new`.
    fn acted(&mut self, old: &View, new: &View) {
        let texts = |view: &View, page: &String| {
            let lines = view.get(page).into_iter().flatten();
            Vec::from_iter(lines.map(|line| line.text.clone()))
        };
        let less = |mut from: Vec<String>, what: &[String]| {
            for text in what {
                if let Some(at) = from.iter().position(|t| t == text) {
                    from.remove(at);
                }
            }
            from
        };
        for page in BTreeSet::from_iter(old.keys().chain(new.keys())) {
            let (was, is) = (texts(old, page), texts(new, page));
            if was != is {
                let act = format!(
                    "{page}: {:?} for {:?}",
                    less(is.clone(), &was),
                    less(was, &is)
                );
                self.acts.push(act);
            }
        }
    }

    /// See [`Seen::titles_above`].
    fn titles_above(&self) -> BTreeMap<String, Vec<String>> {
        let mem = &self.store.mem;
        let mut titles = BTreeMap::new();
        for page in mem.pages() {
            let above = Vec::from_iter(mem.above(&page).iter().map(|block| block.title()));
            if !above.is_empty() {
                titles.insert(page.id().into(), above);
            }
        }
        titles
    }

    /// See [`Seen::page_above`].
    fn page_above(&self) -> BTreeMap<String, String> {
        let mem = &self.store.mem;
        let pages = mem.pages();
        let above = |page: &EntityUri| {
            let above = mem.above(page);
            let of = above.iter().rev().find(|block| pages.contains(&block.id))?;
            Some((page.id().to_string(), of.id.id().to_string()))
        };
        pages.iter().filter_map(above).collect()
    }

    fn places_give_paths(&mut self) {
        let mem = &self.store.mem;
        for page in mem.pages() {
            let above = mem.above(&page);
            if above.is_empty() {
                continue;
            }
            let blocks = above.iter().chain([&mem.blocks[&page]]);
            let titles = Vec::from_iter(blocks.map(|block| block.title()));
            let titles = Vec::from_iter(titles.iter().map(String::as_str));
            if let Ok(path) = self.ports.format.page_file(&titles) {
                let given = self.paths_given.entry(page.id().into()).or_default();
                given.insert(path.as_str().into());
            }
        }
    }

    /// Holon gives the line or page a value that no file can hold, and that a
    /// write tells, or takes it away.
    fn set_unheld(&mut self, id: &str, value: Option<&str>) {
        self.holon(&[BlockWrite::SetField {
            block: EntityUri::block(id),
            field: BlockWriteField::parse(UNHELD).expect("a plain property key"),
            value: value.map(|v| Value::String(v.into())),
        }])
        .expect("the store takes each value");
    }

    /// The lines whose text of now a take-in brought from the file, while the
    /// saved record of the file has only the mark of that text.
    fn landed_without_a_record(&self, store: &View) -> Vec<(String, Landed)> {
        let mut landed = Vec::new();
        for row in &self.records.disk.files {
            let (Some(TakenText::Known(hash)), Base::Known { text: base, .. }) =
                (row.being_taken_in, &row.base)
            else {
                continue;
            };
            let Some(text) = (self.disk.text(row.file.as_str()))
                .filter(|text| TextHash::of(text) == hash)
            else {
                continue;
            };
            let [base, text] =
                [&**base, text].map(|text| read_outline(text).map_or(Vec::new(), |o| o.lines));
            let page = row.page.id();
            for line in store.get(page).into_iter().flatten() {
                let Some(id) = &line.id else { continue };
                let of = |lines: &[OutlineLine]| {
                    let line = lines.iter().find(|l| l.id.as_ref() == Some(id));
                    line.map(|l| l.text.clone())
                };
                if of(&text).as_ref() == Some(&line.text) && of(&base) != of(&text) {
                    let line = Landed {
                        page: page.to_string(),
                        text: line.text.clone(),
                        mark: hash,
                        stopped: false,
                    };
                    landed.push((id.clone(), line));
                }
            }
        }
        landed
    }

    fn put_under(&mut self, page: &str, parent: &str) -> Option<()> {
        let [page, parent] = [page, parent].map(EntityUri::block);
        let mem = &self.store.mem;
        if !mem.is_live(&page) || !mem.is_live(&parent) {
            return None;
        }
        if mem.blocks[&page].parent_id == parent {
            return None;
        }
        let place = Place {
            after: mem.children.get(&parent).and_then(|c| c.last().cloned()),
            parent: parent.clone(),
        };
        let write = BlockWrite::Move {
            block: page.clone(),
            place,
        };
        self.holon(&[write])?;
        if planted_faults::fault!(
            "holon-file-sync::world-a-moved-page-goes-back-to-its-older-place",
            false,
            true
        ) {
            let place = self.store.mem.last_place();
            let block = page.clone();
            let back = BlockWrite::Move { block, place };
            self.store.change(&[], &[back]);
            self.told.append(&mut self.store.told);
        }
        self.under.insert(page, vec![parent]);
        self.under_now();
        Some(())
    }

    fn under_now(&mut self) {
        let blocks = &self.store.mem.blocks;
        for above in self
            .under
            .values_mut()
            .filter(|a| blocks.contains_key(&a[0]))
        {
            above.truncate(1);
            while let Some(block) = blocks.get(&above[above.len() - 1]) {
                above.push(block.parent_id.clone());
            }
        }
    }

    fn holon_edit(&mut self, page: &str, op: Op, at: usize) -> Option<()> {
        let page = EntityUri::block(page);
        if !self.store.mem.is_live(&page) {
            return None;
        }
        if let Op::Field(field) = op {
            self.holon_field(&page, field, at)?;
            let of = fields::FIELDS.iter().position(|f| *f == field);
            self.met([(fields::CHANGED[of.expect("a field")][1], true)]);
            return Some(());
        }
        if op == Op::BringBack {
            return self.undo_deletion(&page, at);
        }
        let word = match op {
            Op::Delete | Op::CutWords => String::new(),
            _ => self.ledger.new_word(),
        };
        let lines = self.store.mem.subtree(&page).split_off(1);
        if let Some(line) = lines.get(at % lines.len().max(1))
            && matches!(op, Op::Append | Op::Replace | Op::CutWords)
        {
            self.met_texts.push((op, shown_text(&line.block)));
        }
        if let Some(line) = lines.get(at % lines.len().max(1))
            && op == Op::Delete
        {
            for gone in self.store.mem.subtree(&line.block.id) {
                (self.deleted_in_holon).extend(word_list(&shown_text(&gone.block)));
            }
        }
        if let Some(line) = lines.get(at % lines.len().max(1))
            && matches!(op, Op::Append | Op::Replace)
            && is_block_text(&shown_text(&line.block))
        {
            let text = with_word(&shown_text(&line.block), &word);
            let content = match line.block.content_type {
                ContentType::Text => text.as_str(),
                ContentType::Source => &text[SOURCE.len()..],
                ContentType::Image => &text[IMAGE.len()..text.len() - 2],
            };
            return self.holon(&[BlockWrite::SetField {
                block: line.block.id.clone(),
                field: BlockWriteField::Content,
                value: Some(Value::String(content.into())),
            }]);
        }
        let op = match op {
            Op::Append => HolonOp::Append,
            Op::Replace => HolonOp::Edit,
            Op::Add => HolonOp::AddAfter,
            Op::AddBelow => HolonOp::AddChild,
            Op::Delete => HolonOp::Delete,
            Op::CutWords => HolonOp::CutWords,
            Op::Field(_) => unreachable!("done above"),
            Op::BringBack => unreachable!("done above"),
        };
        let writes = holon_writes(&self.store, &page, op, at, 0, &word)?;
        self.holon(&writes)
    }

    /// The lines of the page in the last sync that the saved record has.
    fn saved_last_sync(&self, page: &str) -> Vec<Line> {
        let of_page = (self.records.disk.files.iter()).filter(|row| row.page.id() == page);
        let texts = of_page.filter_map(|row| match &row.base {
            Base::Known { text, .. } => Some(view_lines(&read_outline(text).unwrap().lines)),
            Base::None | Base::NotKnown(_) => None,
        });
        Vec::from_iter(texts).concat()
    }

    fn undo_deletion(&mut self, page: &EntityUri, at: usize) -> Option<()> {
        let mem = &self.store.mem;
        let of_page = |lines: &&Vec<StoredBlock>| {
            let top = &lines[0];
            let parent = &top.place.parent;
            !top.block.is_page()
                && mem.is_live(parent)
                && (mem.subtree(page).iter()).any(|line| line.block.id == *parent)
        };
        let mut gone = Vec::from_iter(
            (mem.deletions.values().filter(of_page))
                .map(|lines| (lines[0].block.id.clone(), back_with_all_below(mem, lines[0].clone()))),
        );
        // UNDOEACHLINE1987: the line stands again, and lines below it do not.
        for (top, lines) in &self.user_deletions {
            let mut back: Vec<StoredBlock> = Vec::new();
            for line in lines.iter().filter(|line| !mem.is_live(&line.block.id)) {
                let parent = &line.place.parent;
                if mem.is_live(parent) || back.iter().any(|b| b.block.id == *parent) {
                    back.push(line.clone());
                }
            }
            let here = (mem.subtree(page).iter()).any(|line| line.block.id == *top);
            if mem.is_live(top) && here && !back.is_empty() {
                gone.push((top.clone(), back));
            }
        }
        let (top, back) = gone.get(at % gone.len().max(1))?.clone();
        let text_in_file = |line: &StoredBlock| {
            let id = line.block.id.id();
            let files = self.files_view();
            let mut lines = files.into_values().flatten();
            lines.find(|l| l.id.as_deref() == Some(id)).map(|l| l.text)
        };
        let below = back.len() > 1;
        let reached = text_in_file(&back[0]).is_none();
        let edited = |line: &StoredBlock| {
            text_in_file(line).is_some_and(|text| text != shown_text(&line.block))
        };
        let edited = back[1..].iter().any(edited);
        let create = |block| BlockWrite::Create {
            block: Box::new(block),
            moved_from: None,
        };
        let unseen = self.unseen_deletions.remove(&back[0].block.id).is_some();
        let ids = Vec::from_iter(back.iter().map(|l| l.block.id.id().to_string()));
        // The rules for an undo decide about these lines, not those for a move.
        if planted_faults::fault!(
            "holon-file-sync::judge-an-undone-deletion-is-a-move-off-and-back",
            true,
            false
        ) {
            self.ledger.taken_lines.remove(page.id());
        }
        self.holon(&Vec::from_iter(back.into_iter().map(create)))?;
        self.user_deletions.remove(&top);
        self.met([(UNDONE_AFTER_A_LOOK, !unseen)]);
        let mut back = self.store_view().remove(page.id()).unwrap();
        back.retain(|l| l.id.as_ref().is_some_and(|id| ids.contains(id)));
        let files = self.files_view();
        let file = files.get(page.id());
        let synced = self.saved_last_sync(page.id());
        if unseen {
            let stands = (self.ledger).undone_unseen(page.id(), &back, &synced, &files);
            if stands > 0 {
                *self.excused.entry(UNDONE_UNSEEN).or_default() += stands;
            }
        } else {
            (self.ledger).undone_after_a_look(page.id(), &back, file.is_some());
            if let Some(file) = file {
                (self.ledger).undone_beside(page.id(), &back, &synced, file);
            }
        }
        self.met([
            (BACK_WITH_BELOW, below && reached),
            (BACK_BEFORE_THE_FILE, below && !reached),
            (BACK_BESIDE_AN_EDIT, below && edited),
        ]);
        Some(())
    }

    /// Behind one of the lines of the page, but none of `moves`.
    fn place_behind(&self, page: &EntityUri, moves: &[StoredBlock], at: usize) -> Place {
        let mut targets = self.store.mem.subtree(page).split_off(1);
        targets.retain(|t| moves.iter().all(|m| m.block.id != t.block.id));
        match targets.get(at % targets.len().max(1)) {
            Some(target) => Place {
                parent: target.place.parent.clone(),
                after: Some(target.block.id.clone()),
            },
            None => Place {
                parent: page.clone(),
                after: None,
            },
        }
    }

    fn holon_move(&mut self, page: &str, at: usize, to: &str, to_at: usize) -> Option<()> {
        let [page, to] = [page, to].map(EntityUri::block);
        let lines = |page: &EntityUri| match self.store.mem.is_live(page) {
            true => self.store.mem.subtree(page).split_off(1),
            false => Vec::new(),
        };
        let from = lines(&page);
        let first = from.get(at % from.len().max(1))?;
        let line = first.block.id.clone();
        let moves = self.store.mem.subtree(&line);
        if !self.store.mem.is_live(&to) {
            return None;
        }
        let place = self.place_behind(&to, &moves, to_at);
        if self.store.mem.place_of(&line) == place {
            return None;
        }
        let off = self.ledger.off_in_the_file(page.id(), &self.store_view());
        self.holon(&[BlockWrite::Move { block: line, place }])?;
        let on = View::from([(to.id().to_string(), self.store_view()[to.id()].clone())]);
        self.ledger.typed_over_go(&on, &off);
        self.met([(fields::FIELDS_MOVED, page != to && fields::has_field(&first.block))]);
        Some(())
    }

    /// A new source block or image with new words, as the test writes it.
    fn new_block(&mut self, kind: BlockKind) -> String {
        let word = self.ledger.new_word();
        if kind == BlockKind::Image {
            return format!("{IMAGE}{word}.png]]");
        }
        let line_end = if is_org() { '\n' } else { ' ' };
        format!("{SOURCE}{word}{line_end}{}", self.ledger.new_word())
    }

    fn add_many(&mut self, name: &str, count: usize) -> Option<()> {
        let mut outline = self.can_read(name)?;
        for _ in 0..count {
            let depth = outline.lines.last().map_or(0, |line| line.depth);
            let word = self.ledger.new_word();
            outline.lines.push(plain_line(depth, word));
        }
        self.save(name, &outline);
        Some(())
    }

    fn title_in_file(&mut self, name: &str, new: &str) -> Option<()> {
        if is_org() {
            return None;
        }
        let mut outline = self.can_read(name)?;
        let page = outline.page.clone()?;
        outline.title = Some(new.into());
        self.save(name, &outline);
        self.names_lost.remove(&page);
        // The title of an outline is the one of the page, as if Holon gave it.
        self.ledger.named(&page, Side::Holon, new);
        Some(())
    }

    fn put_block(&mut self, name: &str, at: usize, kind: BlockKind) -> Option<()> {
        assert_ne!(kind, BlockKind::SourceOfItsPlace, "only Holon makes one");
        let mut outline = self.can_read(name)?;
        let depth = outline.lines.get(at)?.depth + 1;
        let block = plain_line(depth, self.new_block(kind));
        outline.lines.insert(at + 1, block);
        self.save(name, &outline);
        Some(())
    }

    fn holon_block(&mut self, page: &str, at: usize, last: bool, kind: BlockKind) -> Option<()> {
        let lines = self.store.mem.subtree(&EntityUri::block(page)).split_off(1);
        let parent = lines.get(at)?.block.id.clone();
        let children = lines.iter().filter(|l| l.place.parent == parent);
        let after = children.last().filter(|_| last).map(|l| l.block.id.clone());
        let text = self.new_block(kind);
        let place = if kind == BlockKind::Image {
            "img"
        } else {
            "src"
        };
        let id = EntityUri::block(&format!("{}::{place}::0", parent.id()));
        let mut block = match is_org() {
            true => org_block(&parent, &text),
            false => Block::new_text(id, parent.clone(), text),
        };
        if kind == BlockKind::Source {
            block.id = EntityUri::block(&format!("s{}", self.ledger.new_word()));
        }
        self.holon(&[BlockWrite::Create {
            block: Box::new(StoredBlock {
                block,
                place: Place { parent, after },
            }),
            moved_from: None,
        }])
    }

    /// In one save: the headline, and the block that stood below it, now below
    /// another one.
    fn paste_block(&mut self, from_name: &str, to_name: &str, paste: PastedBlock) -> Option<()> {
        let from = self.can_read(from_name)?.lines;
        let carried = from.get(paste.at..paste.at + 2)?;
        let [head, block] = carried else {
            unreachable!("two lines");
        };
        if !is_block_text(&block.text) {
            return None;
        }
        let e = plain_line(head.depth, self.ledger.new_word());
        let mut text = block.text.clone();
        if paste.edited {
            text = with_word(&text, &self.ledger.new_word());
        }
        let block = OutlineLine {
            text,
            ..block.clone()
        };
        if paste.how == PasteHow::Copy {
            self.ledger.second_made(&view_lines(carried));
        }
        if paste.how == PasteHow::CutFirst {
            self.cut(from_name, carried);
            self.do_go(paste.between);
        }
        let head = head.clone();
        let carried_there = match paste.below_new {
            true => vec![head, e, block],
            false => vec![block, head],
        };
        self.paste(to_name, None, &carried_there);
        if paste.how == PasteHow::PasteFirst {
            self.do_go(paste.between);
            self.cut(from_name, carried);
        }
        Some(())
    }

    /// The names of the draw: `#n` is the file n of those that a person can
    /// read, `*n` the same without the file `but`, `!n` one that nobody can
    /// read, `+n` a free name, and "" when there is none. Every other name is a
    /// path.
    fn name(&self, name: &str, but: &str) -> String {
        let Some((kind @ ("#" | "*" | "!" | "+"), n)) = name.split_at_checked(1) else {
            return name.into();
        };
        let n: usize = n.parse().unwrap();
        let files = self.page_files();
        let hidden = |f: &String| self.ledger.unreadable.contains(f);
        let of: Vec<String> = match kind {
            "#" => files.into_iter().filter(|f| !hidden(f)).collect(),
            "*" => (files.into_iter().filter(|f| !hidden(f) && f != but)).collect(),
            "!" => (files.into_iter())
                .filter(|f| {
                    hidden(f) && !self.disk.placeholders.contains(f) && !self.disk.is_closed(f)
                })
                .collect(),
            _ => (draw::NAMES.map(String::from).into_iter())
                .filter(|f| !files.contains(f) && !self.disk.is_closed(f))
                .collect(),
        };
        of.get(n % of.len().max(1)).cloned().unwrap_or_default()
    }

    /// `@n` is the page n of those that Holon has.
    fn page_name(&self, name: &str) -> String {
        let Some(n) = name.strip_prefix('@') else {
            return name.into();
        };
        let pages = Vec::from_iter(self.store_view().into_keys());
        let n: usize = n.parse().unwrap();
        pages
            .get(n % pages.len().max(1))
            .cloned()
            .unwrap_or(name.into())
    }

    fn step(&mut self, step: Step) {
        if self.without_the_vault(&step) {
            return;
        }
        self.way.steps += 1;
        self.way.minutes += match step {
            Step::Wait(ms) => usize::try_from(ms / 60_000).unwrap(),
            _ => 0,
        };
        self.adopt();
        self.trace
            .push(format!("{:?} STEP {step:?}", self.now.awake));
        let (first, second) = match step {
            Step::Edit(a, ..)
            | Step::PutBlock(a, ..)
            | Step::SaveByRename(a, ..)
            | Step::ShiftIn(a, _)
            | Step::DeleteFile(a)
            | Step::Title(a, _)
            | Step::NewFile(a, _)
            | Step::OldText(a)
            | Step::Open(a)
            | Step::Readable(a, _)
            | Step::ReadOnly(a, _)
            | Step::Conflict(a, _)
            | Step::Placeholder(a, _)
            | Step::AddMany(a, _)
            | Step::FileTitle(a, _) => (a, ""),
            Step::Rename(a, b) | Step::Exchange(a, b) | Step::CopyFile(a, b) => (a, b),
            Step::Carry(carry) => (carry.from, carry.to),
            Step::SaveAs { from, to, .. } => (from, to),
            Step::PasteBlock(paste) => (paste.from, paste.to),
            _ => ("", ""),
        };
        let first = self.name(first, "");
        let second = self.name(second, &first);
        let first = self.disk.spelled(&first);
        // A file can get another spelling of its own name.
        let second = Some(self.disk.spelled(&second))
            .filter(|there| *there != first)
            .unwrap_or(second);
        if self.disk.folds
            && first != second
            && holon_api::caseless_fold(&first) == holon_api::caseless_fold(&second)
        {
            *self.done.entry(names::RESPELLED.into()).or_default() += 1;
        }
        let (first, second) = (first.as_str(), second.as_str());
        if !first.is_empty() {
            self.trace.push(format!("  of {first} {second}"));
        }
        let (page, to_page) = match step {
            Step::Holon(page, ..)
            | Step::HolonBlock(page, ..)
            | Step::DeletePage(page)
            | Step::BadText(page, _)
            | Step::ShiftHolon(page, _)
            | Step::NewPageBelow(page, ..)
            | Step::ToPage(page, _)
            | Step::TurnToPage(page, ..)
            | Step::Name(page, _)
            | Step::SameWord(page, ..)
            | Step::Types(Typing { page, .. }) => (page, ""),
            Step::Move { page, to, .. } | Step::Under(page, to) | Step::ToLine(page, to, _) => {
                (page, to)
            }
            _ => ("", ""),
        };
        let [page, to_page] = [page, to_page].map(|name| self.page_name(name));
        if !page.is_empty() {
            self.trace.push(format!("  of {page} {to_page}"));
        }
        let of = [first, second].map(|name| self.page_at(name).unwrap_or(name.into()));
        self.acts
            .push(format!("{step:?} of {of:?} {page} {to_page}"));
        // Typed words land at once, each other operation waits for the one before.
        let types = matches!(step, Step::Holon(_, Op::Append | Op::Replace | Op::CutWords, _));
        let new_page = matches!(step, Step::NewPage(_) | Step::UndoTurn(_));
        if types && self.parts.is_some() {
            *self.done.entry("typed while a line turns into a page".into()).or_default() += 1;
        } else if !page.is_empty() || new_page {
            self.all_parts();
            self.turned = self.turned.take().filter(|_| matches!(step, Step::UndoTurn(_)));
        }
        let there = |files: &Self, name: &str| files.disk.text(name).is_some();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let met = self.orders_before(step, first, second);
        let did = match step {
            Step::Edit(_, op, at) => self.edit(first, op, at),
            Step::SaveAs {
                op, at, between, ..
            } => self.save_as(first, second, op, at, between),
            Step::SaveAgain { words, go } => self.save_again(words, go),
            Step::Carry(carry) => self.carry(first, second, carry),
            Step::PutBlock(_, at, kind) => self.put_block(first, at, kind),
            Step::HolonBlock(_, at, last, kind) => self.holon_block(&page, at, last, kind),
            Step::PasteBlock(paste) => self.paste_block(first, second, paste),
            Step::Rename(..) => {
                let open = !self.disk.is_closed(first) && !self.disk.is_closed(second);
                let can = open && there(self, first) && first != second && !second.is_empty();
                can.then(|| {
                    if there(self, second) {
                        let over_its_copy = self.ledger.copies.contains(second)
                            && !self.ledger.new_files.contains(first)
                            && self.page_at(first) == self.page_at(second);
                        if over_its_copy {
                            let text = self.disk.text(first).unwrap().to_string();
                            self.left_paths.push((first.into(), text));
                        }
                        let page = self.page_at(first);
                        if page.is_some() && page == self.page_at(second) {
                            self.ledger.put_over_home.insert(first.into());
                        }
                        self.replaced_by_its_copy(first, second);
                        self.lose_file(second);
                    }
                    self.rename(&[pair(first, second)]);
                })
            }
            Step::Exchange(..) => {
                let both = there(self, first) && there(self, second) && first != second;
                both.then(|| {
                    self.rename(&[pair(first, second), pair(second, first)]);
                    if planted_faults::fault!(
                        "holon-file-sync::judge-an-exchange-gives-names-like-a-rename",
                        true,
                        false
                    ) {
                        let pages = [first, second].map(|file| self.page_at(file));
                        for page in pages.into_iter().flatten() {
                            self.ledger.name_was_exchanged(&page);
                        }
                    }
                })
            }
            Step::CopyFile(..) => self.copy_file(first, second),
            Step::DeleteFile(_) if self.is_the_last(first) => self.all_go(),
            Step::DeleteFile(_) => there(self, first).then(|| {
                let words = words_in(self.disk.text(first).unwrap());
                self.went_with_a_deleted_file.extend(words);
                self.deleted_in_the_copy(first);
                self.lose_file(first)
            }),
            Step::AllGo => self.all_go(),
            Step::RenameFolder(from, to) => {
                let inside = |name: &String| {
                    let rest = name.strip_prefix(from)?.strip_prefix('/')?;
                    Some((name.clone(), format!("{to}/{rest}")))
                };
                let files = self.page_files();
                let paths: Vec<_> = files.iter().filter_map(inside).collect();
                let free = (paths.iter()).all(|(old, new)| {
                    !there(self, new) && !self.disk.is_closed(old) && !self.disk.is_closed(new)
                });
                (!paths.is_empty() && free).then(|| self.rename(&paths))
            }
            Step::Readable(_, true) => {
                let slots = !std::mem::take(&mut self.disk.unread_slots).is_empty();
                self.ledger.unread_slots.clear();
                let file = self.ledger.unreadable.remove(first);
                if file {
                    self.touched.push(path(first));
                }
                (file || slots).then_some(())
            }
            Step::Readable(_, false) => {
                there(self, first).then(|| self.nobody_can_read(&[first.to_string()]))
            }
            Step::Conflict(_, true) => self.conflict(first),
            Step::Conflict(_, false) => self.conflicts_go(),
            Step::Placeholder(_, true) => self.can_read(first).map(|_| {
                self.disk.placeholders.insert(first.into());
                self.nobody_can_read(&[first.to_string()]);
            }),
            Step::Placeholder(_, false) => {
                let back = std::mem::take(&mut self.disk.placeholders);
                self.all_can_read(back)
            }
            Step::Closed(folder, true) => self.close(folder),
            Step::Closed(_, false) => self.open(),
            Step::DiskAway(folder, true) => self.disk_goes(folder),
            Step::DiskAway(_, false) => self.disk_is_back(),
            Step::CloseEmptied(folder, pages) => {
                let read = What::FolderEmptied { pages };
                self.tell(Event::Close(About::File(path(folder)), read));
                Some(())
            }
            Step::SaveByRename(_, at, freed) => self.save_by_rename(first, at, freed),
            Step::NewFile(_, page) => self.new_file(first, page),
            Step::NewPage(title) => {
                let place = self.store.mem.last_place();
                let (writes, _) = self.page_with(title, &[0], place);
                let did = self.holon(&writes);
                self.pages_at_new_files();
                did
            }
            Step::NewPageBelow(_, title, at) => {
                let lines = page_lines(&self.store, &EntityUri::block(&page));
                lines.get(at % lines.len().max(1)).and_then(|line| {
                    let place = Place {
                        parent: line.block.id.clone(),
                        after: None,
                    };
                    let (writes, _) = self.page_with(title, &[0], place);
                    self.holon(&writes)
                })
            }
            Step::BringBack => {
                let stays = |(path, _): &&(String, String)| self.all_went.values().any(|p| p == path);
                let last = self.lost.iter().rfind(stays).or(self.lost.last());
                (last.cloned()).and_then(|(name, text)| self.bring_back(&name, &text))
            }
            Step::Checkout(come) => self.checkout(come),
            Step::Holon(_, op, at) => {
                self.edit_beside_a_word_that_is_back(&page);
                self.holon_edit(&page, op, at)
            }
            Step::Move { at, to_at, .. } => self.holon_move(&page, at, &to_page, to_at),
            Step::DeletePage(_) => self.delete_page(&page),
            Step::HangEnds(good) => self.hung_call.take().map(|(id, reply)| {
                let file = self.ledger.hung.pop().expect("this change hangs");
                // The job can be the one of the new name of this file.
                let of_job = std::mem::take(&mut self.ledger.hung);
                let jobs = std::mem::take(&mut self.ledger.hung_jobs);
                self.ledger.hung_reads.clear();
                // The job tells its time limit about its own file, also when the
                // call was about another one and failed.
                let jobs = planted_faults::fault!(
                    "holon-file-sync::judge-the-time-limit-is-told-only-about-the-file-of-the-call",
                    jobs,
                    BTreeSet::new()
                );
                let over = "the job took too long and starts again".to_string();
                (self.ledger.failed).extend(jobs.into_iter().map(|job| (Some(job), over.clone())));
                let reply = match (good, &reply) {
                    // The job of this call tells it when its time limit is over.
                    (true, _) => {
                        let files = of_job.into_iter().chain([file]);
                        (self.ledger.failed).extend(files.map(|file| (file, over.clone())));
                        reply
                    }
                    (false, Reply::Read(_)) => {
                        let reason = "the read that hung failed".to_string();
                        self.ledger.failed.push((file, reason.clone()));
                        Reply::Read(DiskSeen::Unreadable(Reason(reason)))
                    }
                    (false, _) => {
                        let reason = "the change that hung failed".to_string();
                        self.ledger.failed.push((file, reason.clone()));
                        Reply::Change(FileEnd::NotKnown(Reason(reason)))
                    }
                };
                self.hub.end(id, reply);
                self.spawn(Vec::new());
            }),
            Step::HoldRemoval => self.hold_removal(),
            Step::HoldLanded => self.hold_landed(),
            Step::ToLanding => self.to_landing(),
            Step::HangLanding => self.landing().map(|id| self.release(id, true, Fault::None)),
            Step::RemovalEnds => self.held.take().map(|id| {
                while self.hub.open_ids().contains(&id) {
                    self.release(id, false, Fault::None);
                }
                let hung = &mut self.ledger.hung;
                let held = hung.iter().position(Option::is_none);
                hung.remove(held.expect("the held call hangs"));
            }),
            Step::OldText(_) => self.disk.slots().first().cloned().map(|slot| {
                let old = read_outline(self.disk.text(&slot.0).unwrap()).unwrap();
                self.save(first, &old);
            }),
            Step::NoSwap => Some(self.disk.no_swap = true),
            Step::Folds => Some(self.disk.folds = true),
            Step::AddMany(_, count) => self.add_many(first, count),
            Step::FileTitle(_, new) => self.title_in_file(first, new),
            Step::Name(_, new) => {
                let block = EntityUri::block(&page);
                let is = |title: &String| title == new;
                (self.title(&page).filter(|title| !is(title))).and_then(|old| {
                    self.holon(&[BlockWrite::SetField {
                        block,
                        field: BlockWriteField::Content,
                        value: Some(Value::String(new.into())),
                    }])?;
                    let shown = self.store_view();
                    self.ledger.title_went(&old, Side::Holon, &[&shown]);
                    self.names_lost.remove(&page);
                    let taken_in = (self.records.disk.files.iter())
                        .find(|r| r.page.id() == page && r.base_file.is_none())
                        .map(|r| judge::stem(r.file.as_str()).to_string());
                    if taken_in.is_some_and(|stem| self.ledger.name_was_taken_in(&page, &stem)) {
                        *(self.excused.entry(judge::NEWER_TITLE)).or_default() += 1;
                    }
                    self.ledger.had_the_title(&page, &old);
                    self.ledger.named(&page, Side::Holon, new);
                    Some(())
                })
            }
            Step::Called(page, name) => Some(self.is_called(page, name)),
            Step::ToLine(_, _, at) => self.to_line(&page, &to_page, at),
            Step::ToPage(_, at) => self.to_page(&page, at),
            Step::Title(_, title) => self.give_title(first, title),
            Step::TurnToPage(_, at, between) => self.turn_to_page(&page, at, between),
            Step::UndoTurn(between) => self.undo_turn(between),
            Step::Under(..) => self.put_under(&page, &to_page),
            Step::ShiftIn(_, shift) => self.shift_in(first, shift),
            Step::ShiftHolon(_, shift) => self.shift_holon(&page, shift),
            Step::SaveLate(at) => self.save_late(at),
            Step::Lose => (!self.touched.is_empty()).then(|| {
                self.touched.clear();
                self.messages_lost = true;
            }),
            Step::Go(times) => {
                self.do_go(times);
                Some(())
            }
            Step::Wait(ms) => {
                self.pass(Duration::from_millis(ms));
                Some(())
            }
            Step::Hang => {
                for _ in 0..STEP_GUARD {
                    if self.free_calls().is_empty() && !self.go(false) {
                        break;
                    }
                }
                self.go(true).then_some(())
            }
            Step::Fails(kind, fault) => self.fails(kind, fault),
            Step::Crash(older) => {
                self.stop_beside_a_half_undone_move();
                self.crash(older);
                Some(())
            }
            Step::CrashOldRecords(commits) => self.lose_records(commits),
            Step::CrashWithoutFile(page) => self.crash_without_file(page),
            Step::Hidden(page) => {
                let hidden = BTreeMap::from_iter(hidden_of(&self.store.mem));
                let trace = self.trace.join("\n");
                let began = format!("secret of {page}");
                assert_eq!(hidden.get(page), Some(&began), "{page}\n{trace}");
                Some(())
            }
            Step::Rest => unreachable!("run does the rests"),
            Step::Switch => self.switch(),
            Step::Vault(there) => self.vault(there),
            Step::EmptyPage(title) => self.empty_page(title),
            Step::SameWord(_, at, more) => self.same_word(&page, at, more),
            Step::AllStand(texts) => {
                self.all_stand(texts);
                Some(())
            }
            Step::NoCopy => {
                self.no_copy();
                Some(())
            }
            Step::Open(_) => self.open_window(first),
            Step::SaveOpen(op, at) => self.save_window(op, at),
            Step::Types(typing) => self.types(typing, &page),
            Step::Answer { at, accept, late } => {
                self.answer(at, accept, late);
                Some(())
            }
            Step::ReadOnly(_, true) => (first.is_empty() || there(self, first)).then(|| {
                self.ledger.read_only.insert(first.into());
            }),
            Step::ReadOnly(_, false) => {
                let paths = std::mem::take(&mut self.ledger.read_only);
                self.ledger.were_read_only.extend(paths);
                Some(())
            }
            Step::UndoRemoval => self.undo_removal(),
            Step::BadText(_, at) => self.bad_text(&page, at),
        };
        if did.is_some() {
            self.orders_after(step, first, met);
        }
        self.look_at_second_files(step, second);
        self.stand_in();
        self.count_all_went();
        let name = format!("{step:?}");
        let name = name.split(['(', ' ']).next().unwrap();
        let did = if did.is_some() { "" } else { " did nothing" };
        self.acts.push(format!("{name}{did}"));
        *self.done.entry(format!("{name}{did}")).or_default() += 1;
    }

    fn title(&self, page: &str) -> Option<String> {
        let page = EntityUri::block(page);
        (self.store.mem.is_live(&page)).then(|| self.store.mem.subtree(&page)[0].block.title())
    }

    fn crash_without_file(&mut self, page: &str) -> Option<()> {
        self.ledger.holon_listened();
        let limit = self.now.awake + LAST_PART;
        loop {
            let has_record = (self.records.disk.files.iter()).any(|r| r.page.id() == page);
            let mut files = self.page_files().into_iter();
            let has_file = files.any(|file| self.page_at(&file).as_deref() == Some(page));
            if !has_record && !has_file {
                break;
            }
            if !self.go(false) && !self.go_on(limit) {
                return None;
            }
        }
        assert!(
            self.store_view().contains_key(page),
            "{page} left the store"
        );
        self.crash(0);
        Some(())
    }

    fn is_called(&mut self, page: &str, name: &str) {
        let lost = self.names_lost.get(page).cloned();
        if lost.is_some() {
            *(self.excused.entry("only the lost store had the name")).or_default() += 1;
        }
        let name = lost.as_deref().unwrap_or(name);
        let mut files = self.page_files();
        files.retain(|file| {
            self.outline(file)
                .is_some_and(|o| o.page.as_deref() == Some(page))
        });
        let title = self.title(page).expect("the page lives");
        if files != [format!("{}.outline", judge::stem(name))]
            && judge::name_waits_after_an_exchange(page, &self.seen(), &self.ledger)
            && !planted_faults::fault!(
                "holon-file-sync::judge-a-page-has-its-name-after-an-exchange-in-a-write",
                false,
                true
            )
        {
            *(self.excused.entry(judge::NAME_AFTER_AN_EXCHANGE)).or_default() += 1;
            return;
        }
        let trace = self.trace.join("\n");
        let file = match page {
            "p1" => format!("{}.outline", judge::stem(name)),
            _ => format!("{name}.outline"),
        };
        assert_eq!(files, [file], "{page}, title {title:?}\n{trace}");
        if is_org() {
            let name = if page == "p1" {
                name
            } else {
                judge::stem(name)
            };
            assert!(
                title == name || names::other_spelling(&title, name),
                "{page}: {title:?} {name:?}\n{trace}"
            );
        }
    }

    fn copy_file(&mut self, from: &str, to: &str) -> Option<()> {
        let page = self.can_read(from)?.page;
        let has_one = |copy: &String| self.outline(copy).unwrap().page == page;
        // Without an id it is one more new file.
        page.as_ref()?;
        if self.ledger.new_files.contains(from)
            || to.is_empty()
            || self.disk.text(to).is_some()
            || self.ledger.copies.iter().any(has_one)
        {
            return None;
        }
        let text = self.disk.text(from).unwrap().to_string();
        self.copy_comes(to, &page?, &text);
        self.copied.insert(self.disk.inode_of(to).unwrap(), text);
        Some(())
    }

    /// Before a person deletes this file by hand. Holon took no text of the copy
    /// in while the file was there to read.
    fn deleted_in_the_copy(&mut self, name: &str) {
        let Some(page) = self.page_at(name).filter(|_| !self.ledger.copies.contains(name)) else {
            return;
        };
        let Some(copy) = self.copy_of(&page) else {
            return;
        };
        let mut rows = self.records.disk.files.iter();
        let was_refused = rows.any(|row| row.file.as_str() == copy && !row.home_unread);
        let copied = self.disk.inode_of(&copy).and_then(|inode| self.copied.get(&inode));
        if let Some(copied) = copied.filter(|_| !was_refused) {
            let copied = view_lines(&read_outline(copied).unwrap().lines);
            let now = view_lines(&self.outline(&copy).unwrap().lines);
            self.ledger.deleted_in_the_copy(&page, &copied, &now);
        }
    }

    /// A second file of the page, whose file is at another path.
    fn copy_comes(&mut self, to: &str, page: &str, text: &str) {
        let page = Some(page.to_string());
        let is_home = |f: &String| !self.ledger.copies.contains(f) && self.page_at(f) == page;
        let from = self.page_files().into_iter().find(is_home);
        let from = from.expect("the page has a file");
        let before = self.files_view();
        self.disk.create(to, text);
        self.ledger.copies.insert(to.into());
        // A program that saves by a rename and a new file does the same, so the
        // path decides: the one where Holon read the page, or the one of its saved
        // record. Nobody can tell the two apart when Holon read the page only at a
        // third path.
        let read_at = |path: &str| {
            let text = self.known.get(path);
            text.is_some_and(|text| read_outline(text).unwrap().page == page)
        };
        let read_before = (page.as_ref()).is_some_and(|page| self.known_of_page.contains_key(page));
        let is_recorded = (self.record_of(to, &page)).is_some_and(|r| !matches!(r.base, Base::None));
        if read_at(to) || is_recorded || read_before && !read_at(&from) {
            self.ledger.twins.insert(to.into());
        }
        self.ledger.were_copies.insert(to.into());
        self.ledger.did(Side::Outside, &before, &self.files_view());
        // Holon deleted the page and did not take the file off yet. It can have
        // read the text only at the path before a rename.
        if let Some(page) = page.filter(|page| !self.store.mem.is_live(&EntityUri::block(page)))
            && self.synced(&from, &page).map(String::as_str) == Some(text)
            && !self.ledger.has_an_own_word(&page, text)
        {
            self.copy_decides(&page, &from);
            *self.excused.entry(COPY_OF_DELETED).or_default() += 1;
        }
        self.touched.push(path(to));
    }

    fn record_of(&self, name: &str, page: &Option<String>) -> Option<&FileRecord> {
        let mut rows = self.records.disk.files.iter();
        rows.find(|row| row.file.as_str() == name && planted_faults::fault!(
"holon-file-sync::judge-a-record-of-another-page-makes-a-twin",
Some(row.page.id()) == page.as_deref(),
true
))
    }

    /// After a stop only the records tell which file was the page: without one
    /// of the two paths nobody can tell them apart.
    fn twins_after_a_stop(&mut self) {
        for copy in self.ledger.copies.clone() {
            let page = self.page_at(&copy);
            let files = self.page_files().into_iter().filter(|f| self.page_at(f) == page);
            if page.is_some() && !{ files }.any(|f| planted_faults::fault!(
"holon-file-sync::judge-a-stop-makes-each-copy-a-twin",
self.record_of(&f, &page).is_some(),
false
)) {
                self.ledger.twins.insert(copy);
            }
        }
    }

    fn seen(&self) -> Seen {
        let (conflicts, never_listed) = (self.disk.vault_files().into_iter())
            .filter(|name| name.contains(CONFLICT))
            .partition(|name| self.listed_conflicts.contains(name) || !self.disk.is_closed(name));
        let jobs: Vec<_> = (self.jobs.iter())
            .filter(|(at, _)| self.now.awake.saturating_sub(LAST_PART) < *at)
            .map(|(_, job)| job)
            .collect();
        let mut seen = Seen {
            store: self.store_view(),
            notices: self.core.as_ref().map_or(Vec::new(), FileSync::notices),
            jobs: jobs.len(),
            one_job_each: judge::one_job_each(&jobs),
            may_double: self.ledger.may_double.clone(),
            both_named: self.ledger.both_named(),
            known: self.known.clone(),
            other_stamp: (self.known_stamps.iter())
                .filter(|(path, read)| {
                    let now = self.disk.shown(path);
                    now.is_some_and(|now| now.stamp != **read)
                })
                .map(|(path, _)| path.clone())
                .collect(),
            undone_after_look: self.ledger.undone_after_look.clone(),
            undone_unseen: self.ledger.undone_unseen.clone(),
            from_a_window: self.ledger.from_a_window(),
            untold: (self.touched.iter())
                .map(|file| file.as_str().to_string())
                .collect(),
            known_of_page: self.known_of_page.clone(),
            conflicts,
            never_listed,
            placeholders: self.disk.placeholders.clone(),
            closed: self.disk.closed.clone(),
            let_go: self.let_go.clone(),
            went_unseen: self.went_unseen.clone(),
            edited_unread: self.edited_unread.clone(),
            taken_along: self.ledger.ever_taken_along(),
            met: self.met_texts.clone(),
            deleted_in_holon: self.deleted_in_holon.clone(),
            went_with_a_deleted_file: self.went_with_a_deleted_file.clone(),
            at_a_free_path: self.at_a_free_path.clone(),
            replaced_beside: self.ledger.replaced_beside.clone(),
            unwanted: (self.off_a_live_page.iter())
                .filter(|text| self.is_unwanted(text))
                .cloned()
                .collect(),
            going: (self.records.disk.no_file.iter())
                .filter(|row| matches!(row.why, WhyNoFile::Going { .. }))
                .map(|row| row.page.id().to_string())
                .collect(),
            known_pages: self.known_pages.clone(),
            all_went: self.all_went.clone(),
            ever_went: self.ever_went.clone(),
            paths_of: self.paths_of.clone(),
            went_first: self.went_first.clone(),
            taken_over: self.taken_over.clone(),
            none_left: self.none_left,
            slots: (self.disk.slots().iter())
                .filter_map(|slot| Some(self.disk.text(&slot.0)?.to_string()))
                .collect(),
            undecided_slots: (self.records.disk.slots.iter())
                .filter(|row| {
                    let text = self.disk.text(&row.name.0);
                    text.is_some_and(|text| TextHash::of(text) != row.decided.1)
                })
                .map(|row| (row.name.0.clone(), row.page.id().to_string()))
                .collect(),
            slot_texts: (self.disk.slots().iter())
                .filter_map(|slot| Some((slot.0.clone(), self.disk.text(&slot.0)?.to_string())))
                .collect(),
            left_a_line: self.left_a_line.clone(),
            deletion_came_off: self.ledger.deletion_came_off.clone(),
            pasted_and_moved: self.pasted_and_moved(),
            acts: self.acts.clone(),
            removed: (self.ledger.tokens.iter())
                .filter(|(token, t)| ledger::is_word(token) && t.at.is_empty())
                .map(|(token, _)| token.clone())
                .collect(),
            wanted: (self.ledger.tokens.iter())
                .filter(|(token, t)| ledger::is_word(token) && !t.at.is_empty())
                .map(|(token, _)| token.clone())
                .collect(),
            paths_given: self.paths_given.clone(),
            titles_above: self.titles_above(),
            page_above: self.page_above(),
            first_at: self.first_at.clone(),
            in_place_of_a_paste: (self.ledger.in_place_of_its_paste.keys())
                .chain(&self.ledger.went_with_a_paste)
                .cloned()
                .collect(),
            unread_in_the_other_branch: &self.only_in_the_other_branch - &self.read_words,
            either_folder: self.ledger.either_folder(),
            made_in_a_rename: self.made_in_a_rename.clone(),
            ..Seen::default()
        };
        seen.find_cuts(&self.ledger);
        for page in self.store.mem.pages() {
            let block = &self.store.mem.blocks[&page];
            seen.titles
                .insert(page.id().into(), [block.title(), shown_title(block)]);
            if is_org() && !block.properties.contains_key("title") {
                seen.named_by_path.insert(page.id().into());
            }
        }
        seen.hidden = hidden_of(&self.store.mem).collect();
        for page in self.store.mem.pages() {
            let below = self.store.mem.subtree(&page);
            let mut values: Vec<_> = (below.iter())
                // In org the loss of a page's own property is of a silent kind.
                .filter(|b| !is_org() || b.block.id != page)
                .filter_map(|b| {
                    let value = b.block.properties.get(UNHELD)?;
                    Some((b.block.id.id().to_string(), value.to_display_string()))
                })
                .collect();
            values.sort();
            if !values.is_empty() {
                seen.unheld.insert(page.id().into(), values);
            }
        }
        for slot in &self.records.rows_gone {
            if let Some(text) = self.disk.text(&slot.0) {
                seen.lost_slots.insert(slot.0.clone(), text.to_string());
            }
        }
        for name in self.disk.vault_files() {
            if name.contains(CONFLICT) {
                continue;
            }
            let text = self.disk.text(&name).unwrap().to_string();
            if name.contains(".kept-") {
                if judge::is_copy_of_a_page_without_a_file(&text, &self.ledger) {
                    seen.copies_without_a_file.insert(text.clone());
                }
                seen.kept.insert(name, text);
            } else {
                let outline = read_outline(&text).ok();
                let title = outline.as_ref().and_then(|o| o.title.clone());
                let page = outline;
                // Holon writes no id into an empty file before the answer.
                let asks = seen.notices.iter().any(|n| {
                    matches!((&n.about, &n.what), (About::File(f), What::Refused(Cause::Emptied)) if f.as_str() == name)
                });
                let adopted = self.ledger.adopted.get(&name).filter(|_| asks);
                let page = page.map(|o| (o.page.or(adopted.cloned()), view_lines(&o.lines)));
                seen.files.insert(name, VaultFile { text, title, page });
            }
        }
        seen
    }

    fn rest(&mut self) -> Result<Seen, Broken> {
        self.vault_rests()?;
        self.trace.push(format!("{:?} REST", self.now.awake));
        self.pass(REST);
        if std::mem::take(&mut self.messages_lost) {
            self.pass(LAST_PART);
        }
        self.adopt();
        self.free_path_ends();
        self.pages_in_unread_slots_went();
        self.ledger.failed.clear();
        self.count_all_went();
        self.ledger.at_rest();
        self.old_files_that_were_written();
        let mut seen = self.seen();
        let [went, live] = self.ledger.end_beside_an_undo(&seen.store);
        seen.went_beside_an_undo = self.ledger.went_beside_an_undo.clone();
        seen.went_empty = self.ledger.all_went_empty(&seen.store);
        if went > 0 {
            *(self.excused)
                .entry(judge::WENT_BESIDE_AN_UNDO)
                .or_default() += went;
        }
        self.met([(judge::LIVES_BESIDE_AN_UNDO, live > 0)]);
        let double = self.ledger.stays_double(&seen.store);
        if double > 0 {
            *(self.excused)
                .entry("a line that a person cut while Holon wrote its file stays (CUTINSLOT1987)")
                .or_default() += double;
        }
        let moved = std::mem::take(&mut self.ledger.moved_without_a_word);
        *self.excused.entry(MOVED_WITHOUT_A_WORD).or_default() += moved;
        let carried = std::mem::take(&mut self.ledger.carried_old_words);
        if carried > 0 {
            *(self.excused).entry(ledger::CARRIED_OLD_WORD).or_default() += carried;
        }
        *(self.excused)
            .entry("a person moved a line that Holon deleted (MOVEDORDER1987)")
            .or_default() += std::mem::take(&mut self.ledger.wanted_by_order);
        self.trace.push(format!("notices {:?}", seen.notices));
        let told = |is: &dyn Fn(&Notice) -> bool| seen.notices.iter().any(is);
        let beside = [
            (
                "REST beside a file that nobody can read",
                told(&|n| matches!(n.what, What::CannotRead(_))),
            ),
            ("REST beside a folder that nobody can list", {
                !self.disk.closed.is_empty()
            }),
            (
                "REST beside a call that hangs",
                told(&|n| judge::a_call_hangs(n, &self.ledger)),
            ),
        ];
        for (what, _) in beside.into_iter().filter(|(_, is)| *is) {
            *self.done.entry(what.into()).or_default() += 1;
        }
        for (what, n) in std::mem::take(&mut self.ledger.excused) {
            *self.excused.entry(what).or_default() += n;
        }
        let two_texts = self.ledger.two_texts_stay(&seen.store);
        let mut broken = std::mem::take(&mut self.without_reason);
        for (page, id) in two_texts {
            match judge::told_once_that_it_stays(&id, &page, &seen) {
                Some(told) => *self.excused.entry(told).or_default() += 1,
                None => broken.push((7, format!("{}{id} on {page}", judge::TWO_TEXTS))),
            }
        }
        let parents = (self.ledger).parents_stay(&seen.store, |id, page| {
            judge::told_once_that_it_stays(id, page, &seen) == Some(judge::BOTH_STAND[1])
        });
        if parents > 0 {
            *self.excused.entry(judge::PARENT_STANDS).or_default() += parents;
        }
        for (page, above) in &self.under {
            let blocks = &self.store.mem.blocks;
            // A page that goes leaves the page below it at its own place.
            let place = above
                .iter()
                .find(|a| **a == root() || blocks.contains_key(a));
            let is = blocks.get(page).map(|b| &b.parent_id);
            if is.is_some() && is != place {
                let why = format!(
                    "{}{page:?} is at {is:?}, not at {place:?}",
                    judge::PAGE_PLACE
                );
                broken.push((3, why));
            }
        }
        *self.excused.entry(judge::OLD_TITLE_GOES).or_default() +=
            self.ledger.old_titles_go(&seen.store);
        broken.extend(judge(&seen, &self.ledger, &mut self.excused));
        broken.extend(self.empty_pages_rest(&seen));
        let mut way = std::mem::take(&mut self.way);
        // The files that went since the last rest have jobs too.
        let files = seen.files.len() + seen.kept.len() + seen.store.len();
        way.files = planted_faults::fault!(
            "holon-file-sync::judge-counts-no-job-for-the-files-that-went",
            way.files.max(files),
            files
        );
        self.way.files = files;
        *self.done.entry(way.share()).or_default() += 1;
        broken.extend(way.too_long());
        self.count_take_ins();
        let there = self.disk.slots();
        let rows = self.records.disk.slots.iter();
        for row in rows.filter(|row| !there.contains(&row.name)) {
            let slot = &row.name;
            if judge::row_waits_for_a_hang(row.page.id(), &seen, &self.ledger) {
                *self.excused.entry(judge::ROW_WAITS_FOR_A_HANG).or_default() += 1;
                continue;
            }
            broken.push((
                judge::SLOT_ROW,
                format!("{slot:?} is empty, and its row stays"),
            ));
        }
        let mut waiting = 0;
        for file in self.core.iter().flat_map(FileSync::texts_waiting) {
            if judge::told_that_a_call_hangs(file.as_str(), &seen, &self.ledger) {
                *(self.excused.entry(judge::TEXT_WAITS_IN_A_HANG)).or_default() += 1;
            } else if planted_faults::fault!(
                "holon-file-sync::judge-a-text-waits-for-no-slot-whose-look-hangs",
                judge::its_slot_hangs(file.as_str(), &seen, &self.ledger),
                false
            ) {
                *(self.excused.entry(judge::TEXT_WAITS_FOR_A_HANGING_SLOT)).or_default() += 1;
            } else if planted_faults::fault!(
                "holon-file-sync::judge-a-text-waits-for-no-file-that-cannot-be-read",
                judge::told_unreadable(file.as_str(), &seen, &self.ledger),
                false
            ) {
                *(self.excused.entry(judge::TEXT_WAITS_UNREAD)).or_default() += 1;
            } else {
                waiting += 1;
            }
        }
        if waiting > 0 {
            broken.push((judge::TEXT_WAITS, format!("{waiting} texts that were read")));
        }
        broken.retain(|red| match check::waits_for(red) {
            Some(what) => {
                self.waits.entry(what).or_insert(red.1.clone());
                false
            }
            None => true,
        });
        if broken.is_empty() {
            self.ledger.files_with_lines(&seen);
            self.ledger.replaced_is_told(&seen.notices);
            let hangs = |file: &String| judge::told_hanging(file, &seen, &self.ledger);
            if !seen.files.keys().any(hangs) {
                judge::keep_copies_of_older_records(&seen, &mut self.ledger);
                self.refused_beside_its_twin(&seen.notices);
                self.ledger.accept(&seen.store);
                let mut gone = std::mem::take(&mut self.ledger.gone_after_exchange);
                // Beside such a file `accept` keeps what the person deleted.
                let not_accepted = planted_faults::fault!(
                    "holon-file-sync::judge-a-named-limit-ends-at-a-rest-beside-an-unreadable-file",
                    !self.ledger.unreadable.is_empty(),
                    false
                );
                gone.retain(|page| not_accepted || !self.has_a_file(page));
                self.ledger.gone_after_exchange = gone;
                let mut gone = std::mem::take(&mut self.ledger.taken_lines);
                gone.retain(|page, _| {
                    planted_faults::fault!(
                        "holon-file-sync::judge-a-page-with-its-file-again-is-still-gone",
                        !self.has_a_file(page),
                        true
                    )
                });
                self.ledger.taken_lines = gone;
            }
            self.ledger.names_now(&seen);
            self.ledger.hidden_now(&seen);
            self.went_lately = self.all_went.values().cloned().collect();
            self.paths_of.retain(|page, paths| {
                // A page waits for a hanging job for more than one rest.
                let waits = planted_faults::fault!(
                    "holon-file-sync::judge-a-page-waits-for-a-hang-at-its-old-path-for-one-rest",
                    true,
                    false
                );
                if !self.all_went.contains_key(page) {
                    paths.retain(|path| waits && judge::told_hanging(path, &seen, &self.ledger));
                }
                !paths.is_empty()
            });
            for (page, path) in self.pages_with_files() {
                self.paths_of.entry(page).or_default().insert(path);
            }
            if !self.none_left {
                self.known_pages = self.pages_with_files();
            }
            return Ok(seen);
        }
        Err(broken)
    }

    /// After these steps a person changes page p1 in its file and in Holon: so
    /// many calls and events, and so much time, until each side has both.
    pub fn turns_of_an_edit_beside(&mut self, steps: &[Step]) -> (usize, Duration) {
        self.run(steps).expect("the steps are green");
        let begin = self.now.awake;
        self.step(Step::Edit("a.outline", Op::Append, 0));
        self.step(Step::Holon("p1", Op::Append, 2));
        let words = word_list(&self.outline("a.outline").unwrap().lines[0].text);
        let new = [words.last().unwrap().clone(), format!("w{}", self.ledger.words())];
        for turns in 0..STEP_GUARD {
            let [store, files] = [self.store_view(), self.files_view()];
            let has = |view: &View| {
                let text: Vec<_> = view["p1"].iter().flat_map(|l| word_list(&l.text)).collect();
                new.iter().all(|word| text.contains(word))
            };
            if has(&store) && has(&files) {
                return (turns, self.now.awake - begin);
            }
            self.do_go(1);
        }
        panic!("the change of p1 never arrives");
    }

    /// The two sides meet, then the steps, then a last rest.
    pub fn run(&mut self, steps: &[Step]) -> Result<Seen, Broken> {
        self.start();
        self.rest()?;
        for step in steps {
            match step {
                Step::Rest => _ = self.rest()?,
                step => self.step(*step),
            }
        }
        self.rest()
    }
}
