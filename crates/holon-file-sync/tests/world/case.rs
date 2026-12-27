//! One case of the property: the actions of both persons and of the world,
//! and the checks at each rest.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_file_sync::Event;
use holon_file_sync::FileSync;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::Question;
use holon_file_sync::record::Base;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::NoFile;
use holon_file_sync::record::OpenWrite;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;

use super::calls::Call;
use super::calls::Kind;
use super::disk::Fault;
use super::driver::Outside;
use super::driver::World;
use super::editors::Buffer;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::editors::holon_writes;
use super::editors::page_lines;
use super::ends::deleted_without_id;
use super::fault_cases::Extra;
use super::format::OutlineLine;
use super::format::PLAIN;
use super::format::SHOWN;
use super::format::STATE;
use super::format::has_title_line;
use super::format::hidden;
use super::format::is_org;
use super::format::line_values;
use super::format::page_plain;
use super::format::read_outline;
use super::format::shown_in_part;
use super::format::shown_part;
use super::format::write_outline;
use super::in_doubt::InDoubt;
use super::last_save::Into;
use super::last_save::LastSaves;
use super::last_save::in_step;
use super::oracle::Ledger;
use super::oracle::Line;
use super::oracle::Saver;
use super::oracle::Side;
use super::oracle::Why;
use super::oracle::Word;
use super::oracle::hidden_over;
use super::oracle::hidden_values;
use super::oracle::store_full;
use super::oracle::store_lines;
use super::oracle::store_words;
use super::oracle::text_lines;
use super::oracle::word_list;
use super::oracle::words_in;
use super::oracle::words_of_line;
use super::overs::OverSlot;
use super::overs::Overs;
use super::overs::Step;
use super::page_deleted::still_wanted;
use super::sides::Rows;
use super::sides::Sides;
use super::sides::Touched;
use super::sides::sure_deletions;
use super::sides::value_taken_by;
use super::store::Damage;
use super::store::SimStore;

pub const FILE: &str = "page.outline";
pub const BUFFERS: usize = 3;
pub const OVER_BEFORE_ID: &str =
    "Holon brings a line back that a person typed over before it had an id";
const OVER_OFF_PATH: &str =
    "a person typed over a line without its id while a write had the page off its path";
/// Known limit (RETYPED1987).
pub const RETYPED: &str =
    "Holon types a word again that the last sync has and that a person took out of the file";
const PAGE_BACK_AS_SYNCED: &str = "Holon brings a page back with the title of the last sync";
const WINDOW_BESIDE_OLD_RECORDS: &str =
    "an old window saves a word again that the older records have, and the later word stands";
const HALF_SAVE_DELETED: &str = "a person deletes the file after a first half emptied it";
const SLOT_PUT_BACK_UNREAD: &str =
    "a word that an old text put back into a slot goes again before a look";
const SLOT_LINE_NEVER_LOST: &str =
    "a line that the text of a slot lacked is saved there as its row has it";
pub const BACK_AS_WITHOUT_FILE: &str =
    "Holon brings a line back as the last sync of a page without a file has it";
const BARE_ONLY_IN_PAGE: &str =
    "a program saves a line into its slot, then without its id into the page";

const BARE_OF_ANOTHER_NUMBER: &str =
    "a late save changes a line without an id beside another number of new ones";
pub const COPY_TAKES_THE_ID: &str = "a late save keeps an id that stood two times only on the copy";
const BARE_BESIDE_ITS_LINE: &str =
    "a program types in a line whose id it took out, and saves into its slot";

pub const NEW_LINE_OF_TWO_LENGTHS: &str =
    "a program saves a new line into its slot, then with more or fewer words into the page";
pub const NEW_LINE_BELOW_A_DELETED: &str =
    "a new line of a slot is in the page behind another number of new ones, below a deleted line";

pub const CHANGED_BESIDE_ITS_ID: &str =
    "a page save changes a line without an id whose id the last sync has";

pub const BARE_CHANGED_BY_BOTH: &str =
    "a program and Holon change a line that the program shows without its id";

/// The start on a record of the version before, as a reason of
/// [`Case::no_old_text`].
pub const OLD_MARK: &str = "the mark of the version before";
pub const OLDER_STORE: &str = "an older store";

/// Why a start without the old text permits a kept copy: on an older store only
/// when it and the file differ, at the start or by an edit since. A record of
/// the version before permits none.
pub fn start_keeps_a_copy(
    why: Option<&'static str>,
    differs: bool,
    edited: bool,
) -> Option<&'static str> {
    why.filter(|why| *why != OLD_MARK && (*why != OLDER_STORE || differs || edited))
}

#[test]
fn an_older_store_keeps_a_copy_only_beside_another_text() {
    for form in 0..4 {
        let [differs, edited] = [1, 2].map(|bit| form & bit != 0);
        let older = start_keeps_a_copy(Some(OLDER_STORE), differs, edited);
        assert_eq!(older.is_some(), form != 0, "{differs} {edited}");
        assert_eq!(start_keeps_a_copy(None, differs, edited), None);
        let mark = start_keeps_a_copy(Some(OLD_MARK), differs, edited);
        assert_eq!(mark, None);
    }
}

/// Why a window with such a page is not judged line by line.
pub const PAGE_CUT: &str = "a page cut in a letter";
pub const REFUSES: &str = "a side refuses a text";
pub const SLOT_STAYS: &str = "a slot is never freed";

/// A call of this kind that fails for ever keeps a text from one side.
fn refuses_a_text(kind: Kind) -> bool {
    matches!(kind, Kind::Apply | Kind::ApplyDecided | Kind::Change)
}

/// Why the sides are not judged after a call that fails for ever. A slot that
/// stays refuses no text, so it takes no other reason away.
fn why_never(refuses: bool, before: Option<&'static str>) -> &'static str {
    match refuses {
        true => REFUSES,
        false => before.unwrap_or(SLOT_STAYS),
    }
}

/// The words beside a line without its id are checked also when only this
/// reason holds.
pub fn bare_is_checked(not_judged: Option<&str>) -> bool {
    not_judged.is_none_or(|why| [PAGE_CUT, SLOT_STAYS].contains(&why))
}

/// The four kinds in each order of two are the whole input space.
#[test]
fn only_a_slot_that_stays_leaves_the_check_of_a_bare_line_on() {
    let kinds = [
        Kind::FreeSlot,
        Kind::Apply,
        Kind::ApplyDecided,
        Kind::Change,
    ];
    for first in kinds {
        for second in kinds {
            let refuses = refuses_a_text(first);
            let why = why_never(refuses, None);
            let why = why_never(refuses || refuses_a_text(second), Some(why));
            let only_slots = first == Kind::FreeSlot && second == Kind::FreeSlot;
            assert_eq!(
                bare_is_checked(Some(why)),
                only_slots,
                "{first:?} {second:?}"
            );
        }
    }
    let answer = why_never(false, Some("an answer replaces a text"));
    assert!(!bare_is_checked(Some(answer)));
}

/// The start on a file and a page without a base.
pub const NO_BASE: &str = "no base before the first take-in";

/// Two of three rows have the same reason.
pub fn damaged_rows(rows: usize) -> Vec<Reason> {
    let reasons = [
        "the row of a file is cut",
        "the row of a file is cut",
        "the row of a slot is cut",
    ];
    reasons[..rows]
        .iter()
        .map(|why| Reason((*why).into()))
        .collect()
}

pub fn page_id() -> EntityUri {
    EntityUri::block("p1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveHow {
    InPlace,
    /// A new file renamed over the page.
    Rename,
    /// The page is deleted, and later made again.
    DeleteCreate,
    /// The page is emptied, and later written.
    EmptyThenWrite,
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Only as the first step: the steps after it come before the first rest.
    AtOnce,
    Holon {
        op: HolonOp,
        at: usize,
        other: usize,
    },
    /// Holon deletes the page.
    DeletePage,
    /// The user undoes the deletion of the page.
    PageBack,
    Open {
        buffer: usize,
    },
    Type {
        buffer: usize,
        op: TextOp,
        at: usize,
        other: usize,
    },
    Undo {
        buffer: usize,
    },
    Save {
        buffer: usize,
        how: SaveHow,
    },
    /// The second half of a save in two steps.
    Finish {
        buffer: usize,
    },
    /// The editor writes through the file it holds open, wherever its name
    /// went.
    Late {
        buffer: usize,
    },
    /// The user deletes the file while a write of Holon is open, while the page
    /// is deleted in Holon, or while Holon asks about the page: then its path
    /// holds a text that Holon refuses.
    DeleteFile,
    Deliver {
        at: usize,
        double: bool,
    },
    /// An event is lost.
    Lose {
        at: usize,
    },
    WatchLost,
    Release {
        at: usize,
        fault: Fault,
    },
    /// Holds the world at the moment a call of this kind is open.
    RunUntil(Kind),
    /// Runs until a call of this kind is open and ends it with this fault.
    ReleaseKind {
        kind: Kind,
        fault: Fault,
    },
    /// From now on each file that comes off the slot folder ends in the
    /// middle of a letter.
    CutSlots,
    /// The disk does something rare until the next rest.
    Odd(Odd),
    /// The world comes to rest, and a notice stays for an answer.
    Settle,
    /// A call parked by [`Fault::Late`] comes back now.
    EndLate {
        at: usize,
    },
    /// A person answers a question of a notice. `old`: with the versions of
    /// another time (a late answer).
    Answer {
        at: usize,
        pick: usize,
        agent: bool,
        old: bool,
    },
    /// The user closes a notice about a line.
    Close {
        at: usize,
    },
    /// The user closes the notice of a kept copy.
    CloseCopy {
        at: usize,
    },
    /// The process ends; the next start finds the store `back` saves older.
    Crash {
        back: usize,
    },
    /// The process ends; the next start finds the records so many commits
    /// older, and all else as it was.
    CrashOldRecords {
        commits: usize,
    },
    FolderGone,
    /// From the next start on so many rows of the records cannot be read.
    DamageRows(usize),
    /// A line of the page in the store cannot be read, or can again.
    DamagePage {
        at: usize,
        lines_gone: bool,
    },
    /// The program is told to stop, ends and starts again.
    Stop,
    Advance {
        ms: u64,
    },
    Sleep {
        ms: u64,
    },
    /// The lines `l1`, `l2`.. of the start that the page has now are these.
    Lines(&'static [&'static str]),
    /// The world goes on for this time with no fault.
    Pass {
        ms: u64,
    },
    /// The text of the page is in the store now, though no rest came.
    Arrived,
    /// This step; it can find nothing to do (a step of a random red).
    Maybe(&'static Action),
    Rest,
    /// A step that only the cases in `fault_cases` use.
    Extra(Extra),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Odd {
    SecondName,
    /// Only for the fixed cases: a file with two names comes into a slot.
    Planted,
    NotStill,
    PartUnreadable,
    /// Only for the next exchange.
    PageOpen,
}

/// What one save into the page changed.
pub struct PageSave {
    buffer: usize,
    /// The texts of the page that the core had got before.
    looks: u64,
    save: u64,
    /// The page before it, what its program had read, and what it wrote.
    pub texts: [String; 3],
    before: Touched,
    after: Touched,
    /// Its number in the ledger.
    by: u64,
    pub allows: Allows,
}

pub const OVER_PART_AGAIN: &str =
    "a later save of the page still lacks a value that the store shows in part";

/// What the text of one save into the page permits at rest.
#[derive(Debug, Default)]
pub struct Allows {
    /// A kept copy.
    pub copy: Option<&'static str>,
    pub old_buffer: bool,
    /// The lines whose id it took out, and that had it before.
    dropped: BTreeSet<EntityUri>,
    /// The words that can stand two times since then.
    twice: Vec<String>,
    /// The lines that it took off the page unread, with their hidden values.
    pub hidden_over: Vec<(EntityUri, String)>,
    over_part: Vec<(EntityUri, String)>,
}

/// What the side that typed alone in a window expects at rest.
#[derive(Debug, Clone)]
pub enum Expect {
    Holon(Vec<(Line, Option<String>)>),
    File(Vec<Line>),
}

/// The text of the file, and the lines of the page in the store.
pub type BothSides = (String, Vec<(Line, Option<String>)>);

pub struct Case<'a> {
    /// The text of the file that the last answer put aside.
    pub discarded: Option<String>,
    /// The words of this text that the last sync lacks, saved again before the
    /// job of the answer ended.
    pub discarded_again: BTreeSet<String>,
    pub world: World<'a>,
    pub ledger: Ledger,
    pub buffers: Vec<Option<Buffer>>,
    pub half: Vec<Option<SaveHow>>,
    pub typed_holon: bool,
    pub typed_file: bool,
    pub restarted: bool,
    pub faults: u64,
    /// Since the last rest a line of the page could not be read.
    pub page_was_damaged: bool,
    /// No event tells the core of a change of the disk since the last rest:
    /// only a listing or a look at a slot finds it.
    pub missed: bool,
    /// A call hung or came back late since the last rest.
    pub slow: bool,
    /// The kinds of the calls that failed since the last rest.
    pub failed: BTreeSet<Kind>,
    /// Notices that a fault excused at the last rest: gone at the next rest
    /// without a fault (O6).
    pub fault_notices: Vec<Notice>,
    pub notices_at_rest: Vec<Notice>,
    /// What stood each time before a person helped a refusal.
    pub before_help: Vec<Vec<Notice>>,
    pub expect: Option<Expect>,
    /// The half saves beside which a program wrote into a file that came off.
    pub late_slot: [bool; BUFFERS],
    /// A program wrote into a file that came off since the last rest: a save of
    /// the page does not know that text.
    pub late_in_slot: bool,
    pub overs: Overs,
    /// Values that the file does not show whole, set by Holon at a line whose
    /// shown value the file had changed before.
    pub over_shown: BTreeMap<EntityUri, Value>,
    /// Lines of [`Case::over_shown`] that Holon deleted after it set the value.
    pub deleted_over: BTreeSet<EntityUri>,
    /// The page before the first half of a save emptied or deleted it.
    pub before_half: [String; BUFFERS],
    /// The first half went with the file that a person deleted.
    pub half_gone: [bool; BUFFERS],
    /// The lines that Holon brought back since the first half of a save.
    pub back_in_half: [BTreeSet<EntityUri>; BUFFERS],
    /// The program whose first half was the last one, and the page before all
    /// first halves that stand open.
    pub emptied: (usize, String),
    /// Text and shown field of the lines that the store has at its start and
    /// the saved base lacks, until the first good take-in: with an older store
    /// or without a base.
    pub older_only: BTreeMap<EntityUri, (String, Option<String>)>,
    /// Text and shown field of all lines that an older store had at its start,
    /// until the first good take-in.
    pub older_values: BTreeMap<EntityUri, (String, Option<String>)>,
    /// The ones of `older_only` that the last saved page lacks: they come back.
    pub older_extra: BTreeMap<EntityUri, (String, Option<String>)>,
    /// The last saved text, when no take-in was done since a start without a
    /// base.
    pub saved_without_base: Option<String>,
    /// The lines of each LinesStay that the person closed since the last rest.
    pub stay_closed: BTreeSet<EntityUri>,
    /// The texts of the last line of the trace that shows them.
    pub shown_texts: String,
    pub hidden_before: BTreeMap<EntityUri, Value>,
    /// What Holon wrote on the page itself and an org file does not show.
    pub plain: BTreeMap<String, Value>,
    /// Holon deleted the page with these values; its file does not know them.
    pub plain_gone: bool,
    /// Ids that a person took out of the file.
    pub dropped: BTreeSet<EntityUri>,
    /// The text of the page file that a person took away.
    pub file_went: Option<String>,
    /// Ids that a program put into the file while the store had deleted them.
    pub made_again: BTreeSet<EntityUri>,
    /// The store holds a line that the format cannot write.
    pub bad: bool,
    /// The kept copies that a notice of an earlier run named.
    pub told_copies: BTreeSet<String>,
    /// The first notice that names a wrong side. It is a red behind all others:
    /// a lost word comes first.
    pub wrong_notice: Option<String>,
    pub closed_copies: super::kept_told::ClosedCopies,
    /// A call ended with "no try will work until something changes".
    pub never: bool,
    /// One of these calls keeps a text from a side.
    pub refuses: bool,
    /// The questions that were shown, for a late answer.
    pub asked_before: Vec<Question>,
    /// The last answer, given while nothing else waited to be told.
    pub answered: Option<Question>,
    /// The number of reads of the page at the last answer.
    pub reads_at_answer: usize,
    /// The last answer came while the folder was gone, or while the format
    /// could not write a line of the page.
    pub answer_waits: bool,
    /// At the last answer: both sides, the ended answers, `given_up` before it.
    pub at_answer: Option<(BothSides, u64, BTreeSet<String>)>,
    /// The question of an answer that the end of the process cut off, as long
    /// as nobody edits.
    pub forgotten: Option<Question>,
    /// The lines of an older store with another value than the saved base,
    /// until the first good take-in.
    pub older_edits: BTreeSet<EntityUri>,
    /// Words that programs typed into a file that came off, and that no save
    /// put into the page.
    pub only_slot: BTreeSet<String>,
    /// The words of the store that the records lack after a crash that lost
    /// their last commits: for the core Holon typed them since the last sync.
    pub ahead_of_records: BTreeSet<String>,
    /// The numbers of the saves into slots since the last rest.
    pub slot_saves: Vec<u64>,
    /// The words of lines that a save took away unread, with the other lines
    /// that still had them.
    pub unread_held: Vec<(String, BTreeSet<EntityUri>)>,
    /// Holon edited while the job of the last answer ran.
    pub answer_beside_edit: bool,
    /// The lines whose saved note PutBack was permitted before a crash, while
    /// the note stays.
    pub noted_put_back: BTreeSet<EntityUri>,
    /// The lines that Holon deleted and that a text has whose take-in had saved
    /// its mark when the process ended; the saved base lacks them.
    pub marked_back: BTreeSet<EntityUri>,
    /// Every line that a program deleted in the file in this case.
    pub file_deleted: BTreeSet<EntityUri>,
    /// Holon brought its page back: did a view show the deletion before that?
    pub back_seen: Option<bool>,
    /// The values of the page itself that store and file showed alike.
    pub common_heads: [Option<String>; 3],
    /// The lines of such a text at the last crash that the saved base lacks.
    pub marked_lines: BTreeSet<EntityUri>,
    /// The words of Holon that an old buffer saved over last, and the number of
    /// the base then.
    pub over_old: (u64, BTreeSet<(u64, String)>),
    pub records_went_back: bool,
    /// The page before the last edit in Holon that only moved lines.
    pub before_move: Option<Rows>,
    /// For [`Extra::ParentsStand`].
    pub remembered_parents: BTreeMap<EntityUri, Option<EntityUri>>,
    pub remembered_order: Vec<EntityUri>,
    /// For [`Extra::LinesStand`].
    pub remembered: BTreeMap<EntityUri, (String, Option<String>)>,
    /// What each side changed since the last rest.
    pub sides: Sides,
    pub last_saves: LastSaves,
    /// The lines that Holon brought back while the page lacked them, and that
    /// no save of a program found in the page since.
    pub back_unshown: BTreeSet<EntityUri>,
    /// The saves into the page since the last rest.
    pub page_saves: Vec<PageSave>,
    /// The saves since the last rest that made the page file again, as in
    /// [`PageSave::texts`].
    pub made_page: Vec<(usize, [String; 3])>,
    /// The last save of the page came after a stop in a take-in.
    pub doubt: Option<InDoubt>,
    /// Set when a program left the page cut in a letter, if the core was at
    /// rest then.
    pub cut_state: Option<super::notices::AtCut>,
    /// Words that an answer can take away.
    pub given_up: BTreeSet<String>,
    /// The words that a cut write of a program took while the store lacked
    /// them.
    pub cut_off: BTreeSet<String>,
    /// The page with its lines as Holon deleted it, until a rest shows it live.
    pub page_deleted: Option<Vec<StoredBlock>>,
    /// At this rest the page that Holon deleted is live by a save that the
    /// record did not know.
    pub page_lives_by_save: bool,
    /// And a note about its life says so.
    pub life_told: bool,
    /// The words of the file as a person deleted it, until a file is there
    /// again.
    pub person_deleted: Option<BTreeSet<String>>,
    /// The store when a person deleted the file, if it had no news of Holon.
    pub store_at_deletion: Option<Rows>,
    /// Texts of lines that the file has and the older last sync has in another
    /// form.
    pub not_in_old_base: BTreeSet<String>,
    /// The text that a write had taken off the path when the last records were
    /// lost, until a file is there again.
    pub taken_off_unrecorded: Option<String>,
    /// The page when file and store last had the same lines.
    pub common: Rows,
    /// The open write during which the user deleted the file.
    pub deleted_in: Option<u64>,
    /// Since the last rest a person deleted the file while a write was open.
    pub deleted_beside_write: bool,
    /// The slot of that write.
    pub slot_beside_deleted: Option<String>,
    /// This slot had the old file at the end of the process.
    pub old_file_in_slot: bool,
    /// The saved states of the store before Holon deleted the page.
    pub saved_at_deletion: usize,
    /// Since the last rest the process ended when the store had saved the
    /// deletion of the page and then its return.
    pub return_saved: bool,
    /// A start that must change nothing: the text and file of the page.
    pub quiet: Option<(String, u64)>,
    /// The saved notes were damaged: the next rest shows a vault notice that
    /// it cannot read them.
    pub notes_lost: bool,
    /// Why a kept copy is allowed at the next rest without two sides or a
    /// fault (O4).
    pub copy_allowed: Option<&'static str>,
    /// Holon brought the page back after a start that found it deleted: the
    /// texts that this start had read before.
    pub start_decided: BTreeSet<TextHash>,
    /// Words of Holon that only the open write of the record has: the store is
    /// older than it, and the file does not show it.
    pub copy_needed: BTreeSet<String>,
    /// Lines that Holon deleted while the last sync, or the page before the
    /// first one, had them without an id.
    pub deleted_bare: BTreeSet<EntityUri>,
    /// Titles in a slot beside another title of Holon: a kept copy has them.
    pub title_copies: BTreeSet<String>,
    /// Nobody can know the text from before the differences of both sides: the
    /// text of the file stands, and a copy keeps the one of the store. The
    /// kind of the start.
    pub no_old_text: Option<&'static str>,
    /// The file and the older store differed at the start.
    pub older_differs: bool,
    /// The notice that the user read and did not close yet.
    pub read_notice: Option<Notice>,
    /// The slot whose file a person deleted.
    pub deleted_slot: Option<String>,
    /// A program saved a line that the store has in another form than the text
    /// that the program read last.
    pub old_buffer_conflict: bool,
    /// The start found the file and no base: what an edit before the first good
    /// take-in is called.
    pub no_base_yet: Option<&'static str>,
    /// The record is one of the version before, which marks each file as being
    /// taken in and does not know its text. Until a take-in ends
    /// well.
    pub old_mark: bool,
    /// The texts of the lines that Holon moved before the first take-in of a
    /// file without a base.
    pub moved_early: BTreeSet<String>,
    /// The last save of the page took the line of the title away, and Holon
    /// typed no title since.
    pub title_line_gone: bool,
    /// The last save of the page had no `#+TODO:` line, and the file has none
    /// since.
    pub todo_line_gone: bool,
    /// The quality results of all rests.
    pub quality: Vec<super::quality::Found>,
}

pub const ONLY_THE_RECORD_HAS_IT: &str =
    "Holon took a word of the last sync out of the store, and only the saved record knows the sync";

/// The words of `text` that were not in the last sync: `base` is the last text
/// that the test knows as synced. The saved base alone proves no sync: Holon
/// must have had the word too.
fn words_without_a_sync(text: &str, base: &str, record: &str, ledger: &Ledger) -> BTreeSet<String> {
    let (base, record) = (words_in(base), words_in(record));
    let synced =
        |w: &String| base.contains(w) || (record.contains(w) && ledger.holon_took_out.contains(w));
    words_in(text).into_iter().filter(|w| !synced(w)).collect()
}

/// The core saves no base with a word that Holon never had, so the form is
/// called directly, with each of its inputs.
#[test]
fn a_word_of_the_saved_base_was_synced_only_when_holon_took_it_out() {
    let mut wrong = Vec::new();
    for at in 0..8 {
        let [base, record, out] = [1, 2, 4].map(|bit| at & bit != 0);
        let text = |there| if there { "- w3\n" } else { "- x\n" };
        let mut ledger = Ledger::default();
        ledger.holon_took_out.extend(out.then(|| "w3".to_string()));
        let new = words_without_a_sync("- w3\n", text(base), text(record), &ledger);
        let needs_a_copy = matches!(
            (base, record, out),
            (false, false, _) | (false, true, false)
        );
        if new.contains("w3") != needs_a_copy {
            wrong.push(format!("base {base}, record {record}, taken out {out}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// The words that stand in all of these texts and in none of the others.
fn never_read<const N: usize>(all: [&str; N], none: [&str; 3]) -> Vec<String> {
    let (all, none) = (all.map(words_in), none.map(words_in));
    all[0]
        .iter()
        .filter(|w| all.iter().all(|t| t.contains(*w)) && !none.iter().any(|t| t.contains(*w)))
        .cloned()
        .collect()
}

#[test]
fn only_a_word_that_arrived_and_that_no_text_of_the_program_has_was_never_read() {
    for bits in 0..128 {
        let [shown, old, synced, store, opened, read, saved] =
            [1, 2, 4, 8, 16, 32, 64].map(|b| if bits & b != 0 { "- w8 w1\n" } else { "- w2\n" });
        let words = never_read([shown, old, synced, store], [opened, read, saved]);
        assert_eq!(words.contains(&"w8".to_string()), bits == 15, "{bits}");
    }
}

/// Known limit.
/// Known limit, by line.
pub const UNREAD_LINE_GONE: &str = "a save takes away a line that its program never read, and no other line of the store has its word (#2082)";

/// After a start, a save takes away a word of Holon that only the base of the
/// record that the start read has.
pub const TAKEN_BY_START_BASE: &str =
    "after a start a save takes a word of Holon that the record read at the start has (#2082)";

/// `known` with what the core has after a start; counts each save that takes
/// away a Holon word of `file` that only this addition knows.
fn known_by_start(
    world: &mut World,
    ledger: &Ledger,
    known: &str,
    file: &str,
    saved: &str,
) -> String {
    let by_core = world.known_to_core(known);
    let added = words_in(&by_core)
        .difference(&words_in(known))
        .cloned()
        .collect::<BTreeSet<_>>();
    let holon = |w: &String| ledger.words.get(w).is_some_and(|w| w.side == Side::Holon);
    let saved = words_in(saved);
    if words_in(file)
        .iter()
        .any(|w| added.contains(w) && !saved.contains(w) && holon(w))
    {
        world.counts.add(TAKEN_BY_START_BASE);
    }
    by_core
}

/// #2082, then the line comes back as the last sync has it.
pub const OLD_WINDOW_BACK: &str =
    "Holon brings a line back, and the word that an old window took out may stay away (#2082)";

/// #2082 after a save that never came into the page.
pub const OLD_OVER_KNOWN: &str = "an old buffer saves without a word of Holon that the core has and the file no longer shows (#2082)";

/// #2082: the Holon words that the core has (`known`) and the store still has,
/// that the file no longer shows, and that an old buffer saves without: it
/// never read them, and Holon wrote them after its open (`newer`).
fn old_over_known(
    known: &str,
    file: &str,
    held: &str,
    saved: &str,
    store: &BTreeSet<String>,
    newer: impl Fn(&String) -> bool,
) -> Vec<String> {
    let not = [file, held, saved].map(words_in);
    let gone = words_in(known).into_iter().filter(|w| store.contains(w));
    gone.filter(|w| not.iter().all(|n| !n.contains(w)) && newer(w))
        .collect()
}

/// Each of the six conditions alone off keeps the word.
#[test]
fn an_old_buffer_takes_a_known_word_only_when_it_never_read_it_and_holon_wrote_it_later() {
    for bits in 0..64 {
        let [known, file, held, saved, store, newer] = [1, 2, 4, 8, 16, 32].map(|b| bits & b != 0);
        let text = |there| if there { "- w4\n" } else { "- w1\n" };
        let store: BTreeSet<String> = store.then(|| "w4".to_string()).into_iter().collect();
        let gone = old_over_known(
            text(known),
            text(file),
            text(held),
            text(saved),
            &store,
            |_| newer,
        );
        let want = bits == 1 | 16 | 32;
        assert_eq!(gone.contains(&"w4".to_string()), want, "{bits}");
    }
}

/// Known limit, by line, the other order.
pub const UNREAD_LINE_TYPED_OVER: &str = "a save takes away a line that its program never read, then Holon types over the last other line with its word";

/// #2082 by line: the words of each line of `file` whose id neither `held` nor
/// `saved` has, and that no other line of the store has any more.
pub fn unread_line_words(
    file: &str,
    held: &str,
    saved: &str,
    store: &SimStore,
) -> BTreeSet<String> {
    unread_line_holders(file, held, saved, store)
        .into_iter()
        .filter(|(_, others)| others.is_empty())
        .map(|(word, _)| word)
        .collect()
}

/// The words of the lines that a save takes away unread, each with the other
/// lines of the store that have it.
pub fn unread_line_holders(
    file: &str,
    held: &str,
    saved: &str,
    store: &SimStore,
) -> Vec<(String, BTreeSet<EntityUri>)> {
    let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
    let ids =
        |text: &str| -> BTreeSet<String> { lines(text).into_iter().filter_map(|l| l.id).collect() };
    let (held, saved) = (ids(held), ids(saved));
    let stored = page_lines(store, &page_id());
    let mut words = Vec::new();
    for line in lines(file) {
        let Some(id) = line
            .id
            .filter(|id| !held.contains(id) && !saved.contains(id))
        else {
            continue;
        };
        for word in words_of_line(&line.text, line.shown.as_deref()) {
            let holds = |block: &holon_api::Block| {
                let shown = block.properties.get(SHOWN).and_then(shown_part);
                words_of_line(&block.content, shown.as_deref()).contains(&word)
            };
            let others = stored
                .iter()
                .filter(|l| l.block.id.id() != id && holds(&l.block))
                .map(|l| l.block.id.clone())
                .collect();
            words.push((word, others));
        }
    }
    words
}

/// The words of `waiting` whose lines had them before an edit of Holon and have
/// them no more after it; those leave `waiting`.
pub fn typed_over_last(
    waiting: &mut Vec<(String, BTreeSet<EntityUri>)>,
    old: &Rows,
    new: &Rows,
) -> BTreeSet<String> {
    let holds = |rows: &Rows, word: &String, ids: &BTreeSet<EntityUri>| {
        ids.iter()
            .any(|id| rows.has(id) && rows.words_of(id).contains(word))
    };
    let mut typed_over = BTreeSet::new();
    waiting.retain(|(word, ids)| {
        let gone = holds(old, word, ids) && !holds(new, word, ids);
        if gone {
            typed_over.insert(word.clone());
        }
        !gone
    });
    typed_over
}

/// The input space of one line that a save takes away: the program read it or
/// not, and another line of the store has its word or not.
#[test]
fn an_unread_line_excuses_its_word_only_when_no_other_line_has_it() {
    let saved = "- w1 <<l1>>\n  - w2 <<l2>>\n";
    let file = format!("{saved}  - w2 <<n>>\n");
    for (read, other_has) in [(false, false), (false, true), (true, false), (true, true)] {
        let held = if read {
            file.clone()
        } else {
            saved.to_string()
        };
        let mut store = SimStore::default();
        let page = holon_api::Block::new_text(page_id(), super::format::root(), "page");
        store.mem.blocks.insert(page_id(), page);
        store
            .mem
            .children
            .insert(super::format::root(), vec![page_id()]);
        let l2 = if other_has { "w2" } else { "*w6*" };
        for (id, text) in [("l1", "w1"), ("l2", l2), ("n", "w2")] {
            let id = EntityUri::block(id);
            let block = holon_api::Block::new_text(id.clone(), page_id(), text);
            store.mem.blocks.insert(id.clone(), block);
            store.mem.children.entry(page_id()).or_default().push(id);
        }
        let gone = unread_line_words(&file, &held, saved, &store);
        let want = !read && !other_has;
        assert_eq!(
            gone.contains("w2"),
            want,
            "read {read}, other line has it {other_has}"
        );
        assert!(!gone.contains("w1"), "a line that the save keeps");
    }
}

/// The other order: the save leaves w2 in l2, then an edit takes it from
/// there. Only an edit of Holon of the last line with the word excuses it.
#[test]
fn an_unread_line_excuses_its_word_when_holon_types_over_the_last_other_line() {
    let saved = "- w1 <<l1>>\n  - w2 <<l2>>\n";
    let file = format!("{saved}  - w2 <<n>>\n");
    let store_of = |lines: &[(&str, &str)]| {
        let mut store = SimStore::default();
        let page = holon_api::Block::new_text(page_id(), super::format::root(), "page");
        store.mem.blocks.insert(page_id(), page);
        store
            .mem
            .children
            .insert(super::format::root(), vec![page_id()]);
        for (id, text) in lines {
            let id = EntityUri::block(id);
            let block = holon_api::Block::new_text(id.clone(), page_id(), *text);
            store.mem.blocks.insert(id.clone(), block);
            store.mem.children.entry(page_id()).or_default().push(id);
        }
        store
    };
    let rows = |text: &str| Rows::of_text(text, &page_id()).unwrap();
    // (name, the program read n, a third line, l2 before the edit, l2 after it,
    // excused)
    let cases = [
        ("Holon types over l2", false, false, "w2", "*w6*", true),
        ("the program had read n", true, false, "w2", "*w6*", false),
        ("l2 lost w2 by no hand", false, false, "*w6*", "*w6*", false),
        ("a third line has w2", false, true, "w2", "*w6*", false),
        ("the edit keeps w2", false, false, "w2", "w2 w7", false),
    ];
    for (name, read, third, before, after, want) in cases {
        let held = if read {
            file.clone()
        } else {
            saved.to_string()
        };
        let mut lines = vec![("l1", "w1"), ("l2", "w2"), ("n", "w2")];
        if third {
            lines.push(("l3", "w2"));
        }
        let mut waiting: Vec<_> = unread_line_holders(&file, &held, saved, &store_of(&lines))
            .into_iter()
            .filter(|(_, others)| !others.is_empty())
            .collect();
        let l3 = if third { "  - w2 <<l3>>\n" } else { "" };
        let page = |l2: &str| format!("- w1 <<l1>>\n  - {l2} <<l2>>\n{l3}");
        let excused = typed_over_last(&mut waiting, &rows(&page(before)), &rows(&page(after)));
        assert_eq!(excused.contains("w2"), want, "{name}");
        assert!(
            !excused.contains("w1"),
            "{name}: a line that the save keeps"
        );
    }
}

/// The other order with the word in the shown field: a pasted copy of l2 has
/// it, the save takes the copy away unread, then Holon sets another value on
/// l2.
#[test]
fn an_unread_line_excuses_a_shown_word_when_holon_sets_another_on_the_last_line() {
    let saved = "- w1 <<l1>>\n  - w5 :p=w2: <<l2>>\n";
    let file = format!("{saved}  - w6 :p=w2: <<n>>\n");
    let mut store = SimStore::default();
    let page = holon_api::Block::new_text(page_id(), super::format::root(), "page");
    store.mem.blocks.insert(page_id(), page);
    store
        .mem
        .children
        .insert(super::format::root(), vec![page_id()]);
    for (id, text, shown) in [
        ("l1", "w1", None),
        ("l2", "w5", Some("w2")),
        ("n", "w6", Some("w2")),
    ] {
        let id = EntityUri::block(id);
        let mut block = holon_api::Block::new_text(id.clone(), page_id(), text);
        if let Some(shown) = shown {
            block
                .properties
                .insert(SHOWN.to_string(), Value::String(shown.to_string()));
        }
        store.mem.blocks.insert(id.clone(), block);
        store.mem.children.entry(page_id()).or_default().push(id);
    }
    let rows = |text: &str| Rows::of_text(text, &page_id()).unwrap();
    let page = |l2: &str| format!("- w1 <<l1>>\n  - w5 :p={l2}: <<l2>>\n");
    // (name, the program read n, the shown value of l2 after the edit, excused)
    let cases = [
        ("Holon sets w7 on l2", false, "w7", true),
        ("the program had read n", true, "w7", false),
        ("the edit keeps w2", false, "w2", false),
    ];
    for (name, read, after, want) in cases {
        let held = if read {
            file.clone()
        } else {
            saved.to_string()
        };
        let mut waiting: Vec<_> = unread_line_holders(&file, &held, saved, &store)
            .into_iter()
            .filter(|(_, others)| !others.is_empty())
            .collect();
        let excused = typed_over_last(&mut waiting, &rows(&page("w2")), &rows(&page(after)));
        assert_eq!(excused.contains("w2"), want, "{name}");
    }
}

/// A program saves at the free path: the words of the last sync that it read
/// at its open and that its text lacks, it took out on purpose. Its own save
/// that the core never read can have replaced what it read.
fn removed_at_free_path(ledger: &mut Ledger, base: &str, buf: &Buffer) -> bool {
    ledger.typed_over(base, &buf.opened, &buf.text)
}

/// The program read the word at its open or not, its text has it or not, and
/// the last sync has it or not.
#[test]
fn a_save_at_the_free_path_removes_only_a_word_of_the_last_sync_that_it_read() {
    // (name, read at the open, the saved text has it, the last sync has it)
    let rows = [
        ("read it and lacks it", true, false, true),
        ("read it and still has it", true, true, true),
        ("not in the last sync", true, false, false),
        ("never read it", false, false, true),
    ];
    for (name, read, kept, synced) in rows {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(super::oracle::Side::Holon, false);
        let line = |has: bool| match has {
            true => format!("- {word} <<l1>>\n"),
            false => "- w9 <<l1>>\n".to_string(),
        };
        let buf = super::editors::buffer(0, &line(read), &line(false), &line(kept));
        let base = format!("#+ID: p1\n#+TITLE: page\n{}", line(synced));
        let removed = removed_at_free_path(&mut ledger, &base, &buf);
        assert_eq!(removed, name == "read it and lacks it", "{name}");
    }
}

pub const OLD_TEXT_IN_SLOT: &str = "a second half writes its old text into the slot, over a word of Holon that it never read (#2082)";
/// #2082: Holon had taken the word in.
pub const OTHER_WORD_IN_SLOT: &str = "a second half writes its old text into the slot, over a word of another program that it never read";
/// Known limit.
pub const OLD_TEXT_AFTER_DELETION: &str = "a program saves its old text at the path of the page that the user deleted, over a word of Holon that it never read (#2082)";

/// Known limit.
pub const TAKEN_OUT_UNSEEN: &str =
    "a program takes out a value, and its slot had no old text of the line";
/// Known limit.
pub const OLD_TEXT_AFTER_DELETED_FILE: &str =
    "an old window saves after a person deleted the file, over a word that it never read (#2082)";
pub const KEEP_FAILED_THEN_SAVED: &str =
    "a program saves over a slot text whose kept copy the disk did not write";
pub const WORD_CUT_OFF: &str = "the write of a program into the page ends inside a word";
pub const TAKEN_OUT_FOR_GOOD: &str = "an unread save takes a word out that was away only beside another one, then a person deletes the file";
pub const TYPED_OVER_BEFORE_SLOT: &str =
    "a save empties the page over a word that it types over, and its text goes into the empty slot";
pub const TAKEN_OUT_THEN_DELETED: &str =
    "an unread save takes a word out, then a person deletes the file";
pub const OPENED_EMPTY: &str =
    "a window that opened the file empty saves over synced words that it never read (#2082)";
pub const OLD_TEXT_AT_FREE_PATH: &str = "a program saves its last text at the path that a write of Holon left free, over a word that it never read";

/// The program never read the word, and its text lacks it: only both together
/// excuse it. Four fixed forms are the whole input space.
#[test]
fn a_program_excuses_only_a_word_that_it_neither_read_nor_saved() {
    for form in 0..4 {
        let [read, saved] = [1, 2].map(|bit| form & bit != 0);
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let word = ledger.type_word(Side::Editor, false);
        let text = |has: bool| if has { word.as_str() } else { "" };
        ledger.save_begins();
        let some = ledger.overwritten(std::slice::from_ref(&word), text(read), text(saved));
        let excused = ledger.words[&word].excused.is_some();
        assert_eq!((some, excused), (!read && !saved, some), "form {form}");
    }
}

pub const SAVE_UNDER_WRITE: &str = "the file of a save came off by a write of Holon that was open";

/// A save emptied the page `shown`, which its program had read as `read`, and
/// writes `saved` into the empty file that came off: the words that it types
/// over on the lines that it still has. `true`: one was not excused before.
fn typed_over_before_slot(ledger: &mut Ledger, [shown, read]: [&str; 2], saved: &str) -> bool {
    ledger.typed_over(&lines_still_there(shown, saved), read, saved)
}

/// Only a word that its program had read, on a line that it still has, with
/// another word there.
#[test]
fn a_save_into_an_empty_slot_types_only_over_a_word_that_its_program_read() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- a <<l1>>\n{line}");
    for saw in [false, true] {
        for line in ["same", "other", "none"] {
            let mut ledger = Ledger::default();
            let word = ledger.type_word(Side::Editor, false);
            let over = ledger.type_word(Side::Editor, false);
            ledger.entered([&word]);
            let shown = text(&format!("- {word} <<l3>>\n"));
            let read = if saw { shown.clone() } else { text("") };
            let saved = match line {
                "same" => shown.clone(),
                "other" => text(&format!("- {over} <<l3>>\n")),
                _ => text(""),
            };
            let some = typed_over_before_slot(&mut ledger, [&shown, &read], &saved);
            let excused = ledger.words[&word].excused.is_some();
            assert_eq!(some, excused);
            assert_eq!(excused, saw && line == "other", "saw {saw}, line {line}");
        }
    }
}

/// The lines of `old` that `new` still has, by id. A text in a file that came
/// off removes no line: only a changed line loses its words there.
fn lines_still_there(old: &str, new: &str) -> String {
    let (Ok(mut old_text), Ok(new)) = (read_outline(old), read_outline(new)) else {
        return String::new();
    };
    old_text
        .lines
        .retain(|l| l.id.is_none() || new.lines.iter().any(|n| n.id == l.id));
    write_outline(&old_text)
}

fn texts_without_id(page: &str) -> Vec<String> {
    let lines = read_outline(page).map(|o| o.lines).unwrap_or_default();
    let lines = lines.into_iter().filter(|l| l.id.is_none());
    lines.map(|l| l.text).collect()
}

/// The text that a person typed over the line `back` in `page`, when the line
/// has no id in `base` and in `page` yet: it stands at the same place among
/// the lines without an id.
fn over_without_id(back: &str, base: &str, page: &str) -> Option<String> {
    let (base, page) = (texts_without_id(base), texts_without_id(page));
    let at = base.iter().position(|text| text == back)?;
    (base.len() == page.len() && page[at] != back).then(|| page[at].clone())
}

/// The texts that the window of the last save (`saves` has the newest first)
/// had read, back over its own saves, when `page` is the text of that save.
fn had_read<'a>(saves: impl Iterator<Item = (usize, &'a [String; 3])>, page: &str) -> Vec<&'a str> {
    let mut saves = saves.peekable();
    let window = saves.peek().map(|(buffer, _)| *buffer);
    let mut own = saves.filter(|(buffer, _)| Some(*buffer) == window);
    let mut now = page;
    let mut texts = Vec::new();
    while let Some((_, [_, read, wrote])) = own.next()
        && wrote == now
    {
        texts.push(read.as_str());
        now = read;
    }
    texts
}

/// Only the window that wrote the page, and only as far back as each save
/// starts from the text of the one before: another program in that window
/// starts from another text.
#[test]
fn a_window_had_read_only_the_texts_of_its_own_saves() {
    let save =
        |buffer, read: &str, wrote: &str| (buffer, ["page", read, wrote].map(str::to_string));
    for (oldest_first, page, want) in [
        (
            vec![save(0, "a", "b"), save(0, "b", "c")],
            "c",
            vec!["b", "a"],
        ),
        (vec![save(1, "a", "b"), save(0, "b", "c")], "c", vec!["b"]),
        (
            vec![save(0, "a", "b"), save(1, "x", "y"), save(0, "b", "c")],
            "c",
            vec!["b", "a"],
        ),
        (vec![save(0, "a", "b"), save(0, "x", "c")], "c", vec!["x"]),
        (vec![save(0, "a", "b")], "other", vec![]),
        (vec![], "c", vec![]),
    ] {
        let saves = oldest_first.iter().rev().map(|(b, texts)| (*b, texts));
        assert_eq!(had_read(saves, page), want, "{oldest_first:?}, {page}");
    }
}

/// Only another text at the place of the line is typed over it: not the same
/// text, not a page that lacks a line, and not a line that the core never
/// read or that has its id.
#[test]
fn a_line_without_an_id_is_typed_over_only_at_its_own_place() {
    let page = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{lines}");
    let read = "- w2\n- w3\n";
    for (base, now, over) in [
        (read, "- w2\n- w8\n", Some("w8")),
        (read, read, None),
        (read, "- w8\n- w3\n", None),
        (read, "- w2\n", None),
        (read, "- w2\n- w8 <<l3>>\n", None),
        ("- w2\n", "- w8\n", None),
        ("- w2\n- w3 <<l3>>\n", "- w2\n- w8\n", None),
    ] {
        let got = over_without_id("w3", &page(base), &page(now));
        assert_eq!(got.as_deref(), over, "base {base:?}, page {now:?}");
    }
}

/// Holon brings line `id` back with `back` between the two halves of a save:
/// the other text that the second half (`read`) writes over it, when its
/// program had the line as `back` at its open (`opened`).
fn half_over(id: &EntityUri, back: &str, opened: &str, read: &str) -> Option<String> {
    let line = |text: &str| {
        Rows::of_text(text, &page_id())
            .filter(|rows| rows.has(id))
            .map(|rows| rows.text_of(id).to_string())
    };
    let over = line(read).filter(|typed| typed != back);
    (line(opened).as_deref() == Some(back))
        .then_some(over)
        .flatten()
}

/// Opened with `back` or with another text, and a second half with `back`,
/// with another text or without the line: only a read `back` under another
/// text gives the text over it.
#[test]
fn a_half_writes_over_a_line_brought_back_only_when_its_program_had_read_it() {
    let id = EntityUri::block("l3");
    let page = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n{line}");
    let (back, other) = ("- w3 <<l3>>\n", "- w8 <<l3>>\n");
    for (opened, read_back) in [(back, true), (other, false), ("", false)] {
        for (read, over) in [(back, None), (other, Some("w8")), ("", None)] {
            let over = over.filter(|_| read_back).map(str::to_string);
            let got = half_over(&id, "w3", &page(opened), &page(read));
            assert_eq!(got, over, "opened {opened:?}, second half {read:?}");
        }
    }
}

/// The last sync of the page in the saved records, and whether only the row of
/// a page without a file has it.
pub fn base_of_page<'a>(saved: &'a Loaded, file: &FileKey) -> (Option<&'a Base>, bool) {
    if let Some(record) = saved.files.iter().find(|r| r.file == *file) {
        return (Some(&record.base), false);
    }
    let row = saved.no_file.iter().find(|row| row.page == page_id());
    (row.map(|row| &row.base), row.is_some())
}

/// The record of the file wins over the row; the row of another page says
/// nothing about this one.
#[test]
fn the_row_of_a_page_without_a_file_has_its_last_sync() {
    let file = FileKey::parse(FILE).unwrap();
    let row = |page| NoFile {
        page,
        why: WhyNoFile::GoneWithNews,
        base: Base::None,
        base_file: file.clone(),
        lines: Default::default(),
        store: None,
        state: None,
    };
    for (page, found) in [
        (Some(page_id()), true),
        (Some(EntityUri::block("p2")), false),
        (None, false),
    ] {
        let saved = Loaded {
            no_file: page.clone().map(row).into_iter().collect(),
            ..Loaded::default()
        };
        let (base, no_file) = base_of_page(&saved, &file);
        assert_eq!((base.is_some(), no_file), (found, found), "{page:?}");
    }
}

/// The text of an exchange that the saved record still has as open, when the
/// file of before stands in its slot: the page showed this text.
fn landed_text(open: &OpenWrite, in_slot: impl Fn(&str) -> bool) -> Option<&str> {
    let FileChange::Exchange { text, .. } = &open.change else {
        return None;
    };
    planted_faults::fault!(
        "holon-file-sync::judge-a-landed-write-is-no-last-sync-for-an-undo",
        in_slot(&open.slot.0),
        false
    )
    .then_some(&**text)
}

/// Without the file of before in its slot, nobody saw the text of the write.
#[test]
fn an_open_write_is_a_last_sync_only_when_it_landed() {
    let path = FileKey::parse(FILE).unwrap();
    let expect = Shown {
        text: "old".into(),
        stamp: Stamp {
            modified_ns: 1,
            size: 3,
            inode: 1,
        },
        young: false,
    };
    let write = |change| OpenWrite {
        change,
        lines: BTreeSet::new(),
        slot: SlotName("s1".into()),
    };
    let exchange = write(FileChange::Exchange {
        path: path.clone(),
        expect: expect.clone(),
        text: "new".into(),
    });
    let remove = write(FileChange::Remove { path, expect });
    assert_eq!(landed_text(&exchange, |slot| slot == "s1"), Some("new"));
    assert_eq!(landed_text(&exchange, |_| false), None);
    assert_eq!(landed_text(&remove, |_| true), None);
}

/// Holon brings back line `id` as the base of the saved record has it, and no
/// write without the line can still come into the file (`write_without`): for
/// the core Holon changed nothing. A look of the core that saved
/// nothing is no look.
fn back_as_synced(write_without: bool, base: Option<&Rows>, store: &Rows, id: &EntityUri) -> bool {
    !write_without && base.is_some_and(|base| base.same_line(store, id))
}

/// The words that a window put back into the page with a text that nobody typed
/// in, and the numbers of these saves. The older records have such a word and
/// the store does not: for the core only Holon changed the line.
fn put_back_by_windows(
    [records, store, file]: [&BTreeSet<String>; 3],
    saves: &[([BTreeSet<String>; 3], u64)],
) -> BTreeMap<String, Vec<u64>> {
    let mut out: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for word in records.intersection(file).filter(|w| !store.contains(*w)) {
        for ([replaced, read, wrote], by) in saves {
            if !replaced.contains(word) && read.contains(word) && wrote.contains(word) {
                out.entry(word.clone()).or_default().push(*by);
            }
        }
    }
    planted_faults::fault!(
        "holon-file-sync::judge-an-old-window-beside-older-records-types-its-words",
        out,
        BTreeMap::new()
    )
}

/// Six texts have the word or not: the whole input space.
#[test]
fn a_window_puts_a_word_back_only_untyped_and_beside_records_that_have_it() {
    for bits in 0..64 {
        let [records, file, read, wrote, store, replaced] = [1, 2, 4, 8, 16, 32]
            .map(|bit| BTreeSet::from_iter((bits & bit != 0).then(|| "w3".to_string())));
        let found = put_back_by_windows([&records, &store, &file], &[([replaced, read, wrote], 7)]);
        let want = BTreeMap::from_iter((bits == 15).then(|| ("w3".to_string(), vec![7])));
        assert_eq!(found, want, "{bits}");
    }
}

/// As [`back_as_synced`], for the title and the drawer of a page: the limit
/// #2082 of a word that an old window saved over stays with the return.
fn page_back_as_synced(write_open: bool, base: Option<&Rows>, store: &Rows) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-page-that-comes-back-asks-for-its-old-title",
        !write_open && base.is_some_and(|base| base.same_head(store)),
        false
    )
}

#[test]
fn a_page_comes_back_as_synced_only_with_the_title_and_drawer_of_its_base() {
    let rows = |head: &str| Rows::of_text(&format!("#+ID: p1\n{head}- w0 <<l0>>\n"), &page_id());
    let store = rows("#+TITLE: w7\n").unwrap();
    for write_open in [false, true] {
        for (base, same) in [
            (rows("#+TITLE: w7\n"), true),
            (rows("#+TITLE: page\n"), false),
            (None, false),
        ] {
            let back = page_back_as_synced(write_open, base.as_ref(), &store);
            assert_eq!(back, same && !write_open, "{write_open} {base:?}");
        }
    }
}

/// A bring-back keeps the excuse of a program that removed the word only when
/// the saved record has the line as the store has it and no write without the
/// line can come. The order of the removal and of Holon's deletion is the same
/// to the core.
#[test]
fn a_bring_back_as_synced_keeps_the_removal_of_a_program() {
    let page = page_id();
    let text = |l1: &str| format!("#+ID: p1\n#+TITLE: page\n- w0 <<l0>>\n{l1}");
    let rows = |l1: &str| Rows::of_text(&text(l1), &page).unwrap();
    let (base, id) = (rows("- w1 <<l1>>\n"), EntityUri::block("l1"));
    // A job read the store in between and saved nothing, or the process ended
    // in between: the saved record has the line as before.
    assert!(back_as_synced(false, Some(&base), &base, &id));
    // A write without the line was carried out: the saved record lacks it.
    let written = rows("");
    assert!(!back_as_synced(false, Some(&written), &base, &id));
    for (open, base_there, store) in [
        (true, true, "- w1 <<l1>>\n"),
        (false, false, "- w1 <<l1>>\n"),
        (false, true, "- w9 <<l1>>\n"),
        (false, true, "- w1 :p=!v: <<l1>>\n"),
        (false, true, "  - w1 <<l1>>\n"),
    ] {
        let base = base_there.then_some(&base);
        assert!(
            !back_as_synced(open, base, &rows(store), &id),
            "{open} {store}"
        );
    }
    // In order: removed by a program before or after the deletion, as synced,
    // then a write without the line lands, then Holon deletes the line again.
    for (before, after, as_synced, lands, again, kept) in [
        (false, true, true, false, false, true),
        (false, true, false, false, false, false),
        (false, false, true, false, false, false),
        (true, false, true, false, false, true),
        (true, false, false, false, false, false),
        // A write without the line lands after the bring-back: strict.
        (false, true, true, true, false, false),
        (false, true, true, false, true, true),
    ] {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Holon, false);
        ledger.entered([&word]);
        if before {
            ledger.excuse([word.clone()], Why::Removed);
        }
        ledger.holon_deleted([word.clone()]);
        if after {
            ledger.excuse([word.clone()], Why::Removed);
        }
        ledger.back(
            &BTreeSet::from([word.clone()]),
            as_synced,
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        if again {
            ledger.holon_deleted([word.clone()]);
        }
        if lands || again {
            ledger.synced_ended([word.clone()]);
        }
        let excused = ledger.words[&word].excused;
        let case = format!("{before} {after} {as_synced} {lands} {again}");
        assert_eq!(excused.is_some(), kept, "{case}");
    }
    // Taken out before the deletion by a person who saw the word or by an old
    // window: it stays away, but not when the window saved only into a slot, a
    // person put the word back, or Holon brings back another line than the last
    // sync has. The reason tells if the person saw the word. `told`: the core
    // still knows the file with the word.
    for (saw, slot, puts_back, told, as_synced, kept) in [
        (true, false, false, false, true, Some(Why::Removed)),
        (true, false, true, false, true, None),
        (true, false, true, true, true, None),
        (false, false, false, false, true, Some(Why::OldBuffer)),
        (false, false, false, false, false, None),
        (false, true, false, false, true, None),
        (false, false, true, false, true, None),
        (false, false, true, true, true, None),
    ] {
        let mut ledger = Ledger::default();
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        let known = if told { word.as_str() } else { "" };
        let mut save = |file: &str, held: &str, saved: &str, slot| {
            ledger.save_begins();
            let nobody = Saver {
                slot,
                ..Saver::nobody()
            };
            ledger.editor_saves(file, known, held, saved, &BTreeSet::new(), &nobody);
        };
        save(&word, if saw { &word } else { "" }, "", slot);
        if puts_back {
            save("", "", &word, false);
            // An old window took it out, and the core still knows the word
            // there: the save that has it again changes nothing.
            let excused = ledger.words[&word].excused.is_some();
            assert_eq!(excused, told && !saw, "saw {saw}, told {told}");
        }
        ledger.holon_deleted([word.clone()]);
        ledger.back(
            &BTreeSet::from([word.clone()]),
            as_synced,
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        let case = format!(
            "saw {saw}, slot {slot}, puts back {puts_back}, told {told}, as synced {as_synced}"
        );
        assert_eq!(ledger.words[&word].excused, kept, "{case}");
    }
}

/// The lines that a write puts into a file that has them as they are: the core
/// cannot see that they were written.
pub fn same_lines(file: &str, written: &str) -> String {
    let values = |text| line_values(text).into_iter().map(|(_, value)| value);
    let written: BTreeSet<String> = values(written).collect();
    let same: Vec<String> = values(file).filter(|v| written.contains(v)).collect();
    same.join("\n")
}

/// A second half writes the old word of a line into a slot. It brings the word
/// back only when the slot has the line in another form (w9 or no line).
#[test]
fn a_second_half_puts_back_only_a_line_that_its_slot_has_otherwise() {
    let text = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- a <<l1>>\n{line}");
    for slot in ["same", "other", "none"] {
        let mut ledger = Ledger::default();
        ledger.saw_file("");
        let word = ledger.type_word(Side::Editor, false);
        ledger.entered([&word]);
        ledger.holon_typed_over([word.clone()]);
        let read = text(&format!("- {word} <<l3>>\n"));
        let file = match slot {
            "same" => read.clone(),
            "other" => text("- w99 <<l3>>\n"),
            _ => text(""),
        };
        ledger.save_begins();
        let opened_at = ledger.tick + 1;
        let known = same_lines(&file, &read);
        ledger.editor_saves(
            "",
            &known,
            &read,
            &read,
            &BTreeSet::new(),
            &Saver {
                opened_at,
                ..Saver::nobody()
            },
        );
        let excused = ledger.words[&word].excused.is_some();
        assert_eq!(excused, slot == "same", "slot {slot}");
    }
}

/// The lines of `older` that the saved page `text` has not: they come back.
fn lines_not_in(
    older: &BTreeMap<EntityUri, (String, Option<String>)>,
    text: &str,
) -> BTreeMap<EntityUri, (String, Option<String>)> {
    let Ok(lines) = text_lines(text) else {
        return BTreeMap::new();
    };
    let rows = Rows::of_text(text, &page_id()).unwrap_or_default();
    let mut extra = older.clone();
    extra.retain(|id, (line, _)| !rows.has(id) && lines.iter().all(|l| l.1 != *line));
    extra
}

/// See [`Case::saved_without_base`].
fn save_without_base(
    no_base_yet: Option<&'static str>,
    world: &World,
    text: &str,
) -> Option<String> {
    let no_base = no_base_yet == Some(NO_BASE) && !world.first_taken && !world.read_first;
    no_base.then(|| text.to_string())
}

impl Case<'_> {
    /// The page that a save of `buffer` goes over, and the text that never came
    /// into it: another program emptied the page and has not written yet.
    fn page_before(&self, buffer: usize, file: &str) -> (String, String) {
        let (other, before) = &self.emptied;
        if file.is_empty() && *other != buffer && self.half[*other].is_some() {
            let unwritten = self.buffers[*other].as_ref().unwrap().read.clone();
            return (before.clone(), unwritten);
        }
        (file.to_string(), String::new())
    }

    pub fn file_text(&self) -> String {
        self.world.disk.text(FILE).unwrap_or_default().to_string()
    }

    /// The page has `text` now: the store shall have it too, and the lines that
    /// only an older store has come back until the first take-in.
    pub fn expect_file(&mut self, text: &str) {
        self.older_extra = match self.world.first_taken {
            true => BTreeMap::new(),
            false => lines_not_in(&self.older_only, text),
        };
        self.saved_without_base = save_without_base(self.no_base_yet, &self.world, text);
        self.expect = text_lines(text)
            .ok()
            .filter(|_| !self.late_in_slot)
            .map(Expect::File);
    }

    pub fn both_sides(&self) -> BothSides {
        (self.file_text(), store_full(&self.world.store, &page_id()))
    }

    pub fn touched(&mut self) {
        self.forgotten = None;
        self.world
            .inbox
            .push(Outside::Touched(self.world.file.clone()));
    }

    /// The editor saves `buffer`: the ledger learns what it removed.
    /// `slot`: it writes through its open file, which is no longer the page.
    fn editor_writes(&mut self, buffer: usize, into: &str, slot: bool) {
        let sides_before = self.sides.file.clone();
        let (before, unwritten) = match slot {
            true => (into.to_string(), String::new()),
            false => self.page_before(buffer, into),
        };
        if !unwritten.is_empty() {
            self.world
                .counts
                .add("a save over a page that the first half of another save emptied");
        }
        self.discarded_again.clear();
        let buf = self.buffers[buffer].as_mut().unwrap();
        let store = Rows::of_store(&self.world.store, &page_id());
        // A file that came off is compared with its own old text.
        let changed =
            |old: &str| super::sides::changed_since_read(old, &buf.text, &store, &page_id());
        let mut allows = Allows {
            old_buffer: changed(&buf.read),
            ..Allows::default()
        };
        let new_rows = Rows::of_text(&buf.text, &page_id()).unwrap_or_default();
        let old = Rows::of_old_text(into, &page_id()).unwrap_or_default();
        let new = new_rows.clone();
        let step = match slot {
            true => Step::Slot {
                old,
                new,
                store: store.clone(),
            },
            false => Step::Page(new),
        };
        self.overs.add(self.ledger.by, step);
        let read_rows = Rows::of_old_text(&buf.read, &page_id())
            .unwrap_or_default()
            .values();
        let page_rows = Rows::of_old_text(into, &page_id())
            .unwrap_or_default()
            .values();
        for (id, (_, shown)) in new_rows.values() {
            let stored =
                (self.world.store.mem.blocks.get(&id)).and_then(|b| b.properties.get(SHOWN));
            let in_part = stored.is_some_and(shown_in_part);
            let again = !slot
                && stored.is_some_and(|stored| self.sides.over_part_again(&new_rows, &id, stored));
            let other = |rows: &BTreeMap<EntityUri, (String, Option<String>)>| {
                rows.get(&id).is_none_or(|(_, old)| *old != shown)
            };
            let first = in_part && (other(&read_rows) || other(&page_rows));
            if again && !first {
                self.world.counts.add(OVER_PART_AGAIN);
            }
            if first || again {
                allows.copy = Some("a value that the store shows in part is replaced in the file");
                allows.over_part.push((id, buf.text.clone()));
            }
        }
        let mut found_without_id = BTreeSet::new();
        if !slot {
            let lines = |text: &str| read_outline(text).map(|o| o.lines).unwrap_or_default();
            let mut texts = [&buf.opened, &buf.read, &buf.text].map(|text| lines(text));
            let mut page = lines(into);
            super::last_save::ids_by_place(&mut texts, &mut page);
            let ([_, _, by_place], new) = (texts, lines(&buf.text));
            let there = lines(into);
            // The core finds a line without its id by its text.
            let by_text = |line: &OutlineLine| {
                let mut same = there.iter().filter(|l| l.text == line.text);
                let id = same.next()?.id.clone()?;
                (same.next().is_none() && new.iter().all(|l| l.id.as_ref() != Some(&id)))
                    .then_some(id)
            };
            for (line, placed) in new.iter().zip(&by_place) {
                if line.id.is_some() {
                    continue;
                }
                let Some(id) = by_text(line).or_else(|| placed.id.clone()) else {
                    continue;
                };
                let id = EntityUri::block(&id);
                found_without_id.insert(id.clone());
                let in_part = (self.world.store.mem.blocks.get(&id))
                    .and_then(|b| b.properties.get(SHOWN))
                    .is_some_and(shown_in_part);
                let there = page_rows.get(&id).is_some_and(|(_, s)| *s != line.shown);
                if in_part && there {
                    allows.copy =
                        Some("a value that the store shows in part is replaced in the file");
                    allows.over_part.push((id, buf.text.clone()));
                }
            }
        }
        // An id two times: `new_rows` is empty.
        for line in read_outline(&buf.text)
            .into_iter()
            .flat_map(|o| o.lines)
            .filter(|_| new_rows == Rows::default())
        {
            let Some(id) = line.id.as_deref().map(EntityUri::block) else {
                continue;
            };
            let in_part = (self.world.store.mem.blocks.get(&id))
                .and_then(|b| b.properties.get(SHOWN))
                .is_some_and(shown_in_part);
            if in_part
                && page_rows
                    .get(&id)
                    .is_some_and(|(_, old)| *old != line.shown)
            {
                self.world
                    .counts
                    .add("a text with an id two times replaces a value shown in part");
                allows.copy = Some("a value that the store shows in part is replaced in the file");
            }
        }
        self.sides
            .over_part
            .extend(allows.over_part.iter().cloned());
        if slot && changed(into) {
            self.copy_allowed =
                Some("a late write into a slot changes a line that the store has in another form");
        }
        let replaced = if slot {
            lines_still_there(into, &buf.text)
        } else {
            before.clone()
        };
        let mut known = self.world.base_text(&buf.text, &buf.typed);
        // The slot with the old text is the proof that the write landed
        // (#2082).
        let landed =
            self.world.landed.as_ref().is_some_and(|l| {
                l.known && l.page == into && self.world.disk.text(&l.slot).is_some()
            });
        if !slot && landed && !words_in(into).is_subset(&words_in(&known)) {
            self.world
                .counts
                .add("a save over a write that landed and whose end is not known");
            known.push_str(into);
        } else if !slot {
            let had = words_in(into);
            let recorded: Vec<_> = had
                .intersection(&self.world.recorded_words)
                .cloned()
                .collect();
            if recorded.iter().any(|w| !words_in(&known).contains(w)) {
                self.world
                    .counts
                    .add("a save over a word of a recorded write, beside a write without a record");
                known.push_str(&format!("\n{}\n", recorded.join("\n")));
            }
        }
        // The core cannot see that somebody saved one of these texts again.
        if slot && into == buf.text {
            known.push_str(&buf.text);
        } else if slot && self.world.came_off_with(buf.inode, &buf.text) {
            self.world
                .counts
                .add("the text with which a file came off is saved into its slot");
            known.push_str(&buf.text);
        } else if slot {
            let again = self.world.came_off_lines(buf.inode, &buf.text);
            if !again.is_subset(&line_values(into)) {
                self.world
                    .counts
                    .add("a line with which a file came off is saved into its slot again");
            }
            for (_, line) in again {
                known.push_str(&format!("{line}\n"));
            }
            let kept = self.world.lines_never_lost(buf.inode, &buf.text);
            if !kept.is_empty() {
                self.world.counts.add(SLOT_LINE_NEVER_LOST);
            }
            for line in kept {
                known.push_str(&format!("{line}\n"));
            }
        }
        let first_time = words_in(&buf.text)
            .into_iter()
            .filter(|w| self.ledger.words.get(w).is_some_and(|w| w.pending))
            .collect::<Vec<_>>();
        // Over a text without lines, and where a person deleted the file, the
        // core compares with the last sync. A page that a write took off its
        // path has no text to save over.
        let synced = self.world.synced_text();
        let there = self.world.disk.text(FILE).is_some();
        let deleted = planted_faults::fault!(
            "holon-file-sync::world-a-save-where-a-file-was-deleted-is-compared-with-no-text",
            !there && self.person_deleted.is_some(),
            false
        );
        let old = synced.filter(|_| !slot && (deleted || there && super::sides::refused(&before)));
        let old = old.unwrap_or(&before).to_string();
        let over = self
            .ledger
            .over_old(&replaced, &known, &buf.read, &buf.text, buf.opened_at);
        if self.over_old.0 != self.world.new_bases {
            self.over_old = (self.world.new_bases, BTreeSet::new());
        }
        if !slot {
            (self.ledger.old_window).saves(&replaced, &buf.read, &buf.text, buf.opened_at);
            let hidden = hidden_values(&self.world.store, &page_id());
            let old_rows = Rows::of_old_text(&old, &page_id()).unwrap_or_default();
            let over = (self.ledger).over_unread(&old, &known, &buf.read, &buf.text, buf.opened_at);
            allows.hidden_over = hidden_over(&old_rows.values(), &buf.text, &over, &hidden);
        }
        let by = self.ledger.by;
        self.over_old.1.extend(over.into_iter().map(|w| (by, w)));
        let own_write = self.world.own_write(slot);
        let by_core = known_by_start(&mut self.world, &self.ledger, &known, &replaced, &buf.text);
        self.ledger.editor_saves(
            &replaced,
            &by_core,
            &buf.read,
            &buf.text,
            &own_write,
            &Saver {
                base: if deleted && !slot { &old } else { "" },
                program: buf.program,
                opened: &buf.opened,
                opened_at: buf.opened_at,
                slot,
                slot_reads: &self.world.slot_reads,
            },
        );
        let looks = self.world.page_looks;
        let unseen = || self.page_saves.iter().filter(|s| s.looks == looks);
        if let Some(first) = unseen().next().filter(|_| !slot) {
            let saves: Vec<u64> = unseen().map(|s| s.by).collect();
            let seen = &first.texts[0];
            let n = (self.ledger).put_back_unseen(seen, &saves, &replaced, &buf.opened, &buf.text);
            if n > 0 {
                self.world.counts.add(PUT_BACK_UNSEEN);
            }
        }
        if !slot {
            let mut unread = words_in(&replaced);
            unread.retain(|w| !words_in(&buf.text).contains(w));
            let synced = words_in(self.world.synced_text().unwrap_or_default());
            if words_in(&buf.read).is_empty() && !unread.is_disjoint(&synced) {
                self.world.counts.add(OPENED_EMPTY);
            }
            let held = unread_line_holders(&replaced, &buf.read, &buf.text, &self.world.store);
            self.unread_held
                .extend(held.into_iter().filter(|(_, others)| !others.is_empty()));
            let gone = unread_line_words(&replaced, &buf.read, &buf.text, &self.world.store);
            if !gone.is_empty() {
                self.world.counts.add(UNREAD_LINE_GONE);
            }
            self.ledger.excuse(gone, Why::OldBuffer);
            let store = store_words(&self.world.store, &page_id());
            let words = &self.ledger.words;
            let newer = |word: &String| {
                let w = &words[word];
                w.side == Side::Holon && w.on_disk_at.is_some_and(|at| at > buf.opened_at)
            };
            let gone = old_over_known(&known, &replaced, &buf.read, &buf.text, &store, newer);
            if !gone.is_empty() {
                self.world.counts.add(OLD_OVER_KNOWN);
            }
            self.ledger.excuse(gone, Why::OldBuffer);
        }
        if slot {
            let mut goes = words_in(into);
            goes.retain(|w| !words_in(&buf.text).contains(w));
            goes.retain(|w| !self.world.slot_reads.contains(w));
            if self.ledger.unread_put_back_goes(&goes, &self.slot_saves) > 0 {
                self.world.counts.add(SLOT_PUT_BACK_UNREAD);
            }
            self.slot_saves.push(self.ledger.by);
            self.only_slot.extend(first_time);
            let unread = words_in(into)
                .intersection(&self.only_slot)
                .filter(|w| !self.world.slot_reads.contains(*w))
                .cloned()
                .collect::<Vec<_>>();
            // The program takes its word away before Holon put it anywhere.
            let disk = &self.world.disk;
            let files = disk.vault_files();
            let copies = files.iter().filter(|f| f.contains(".kept-"));
            let elsewhere: BTreeSet<String> = copies
                .filter_map(|f| disk.text(f))
                .flat_map(words_in)
                .chain(words_in(disk.text(FILE).unwrap_or_default()))
                .chain(store_words(&self.world.store, &page_id()))
                .collect();
            let own: Vec<String> = words_in(into)
                .into_iter()
                .filter(|w| self.only_slot.contains(w) && !elsewhere.contains(w))
                .collect();
            if self
                .ledger
                .typed_over(&own.join("\n"), &buf.read, &buf.text)
            {
                self.world
                    .counts
                    .add("a word goes from a slot before the core could take it");
            }
            if self.ledger.overwritten(&unread, &buf.read, &buf.text) {
                self.world
                    .counts
                    .add("another program saves over a word in a slot before any read of it");
            }
        } else {
            self.only_slot.retain(|w| !words_in(&buf.text).contains(w));
        }
        let ids = super::sides::ids_of;
        let (opened_at, store) = (buf.opened_at, &self.world.store);
        for id in super::sides::taken_out(&buf.read, &buf.text) {
            let id = EntityUri::block(&id);
            if let Some(Value::String(h)) = store
                .mem
                .blocks
                .get(&id)
                .and_then(|b| b.properties.get(hidden()))
            {
                let old: Vec<String> = words_in(h)
                    .into_iter()
                    .filter(|w| {
                        self.ledger
                            .words
                            .get(w)
                            .is_some_and(|w| w.typed_at < opened_at)
                    })
                    .collect();
                self.ledger.excuse(old, Why::Removed);
            }
            if !slot {
                self.sides.file.gone.insert(id.clone());
            }
            let again = self
                .page_saves
                .iter()
                .any(|s| s.allows.dropped.contains(&id));
            if self.dropped.insert(id.clone()) || again {
                allows.dropped.insert(id);
            }
        }
        if !slot {
            for id in ids(&buf.text).difference(&ids(&buf.read)) {
                let id = EntityUri::block(id);
                self.dropped.remove(&id);
                if !self.world.store.mem.is_live(&id) {
                    self.made_again.insert(id);
                }
            }
            // An old window puts back what Holon deleted.
            for id in ids(&buf.text).difference(&ids(&before)) {
                let id = EntityUri::block(id);
                if self.world.holon_deleted.contains(&id) && !self.world.store.mem.is_live(&id) {
                    self.made_again.insert(id);
                }
            }
            let mut sure = sure_deletions(&buf.read, &buf.text, self.world.sure_base(), &page_id());
            sure.retain(|id, _| !found_without_id.contains(id) && !self.sides.in_slot.contains(id));
            self.sides.sure_gone.extend(sure);
        }
        let title_before = self.sides.file.title.clone();
        self.sides
            .saved(&old, &buf.read, &buf.text, &page_id(), slot);
        if !slot {
            self.sides
                .old_window(&buf.read, &buf.text, self.world.synced_text(), &page_id());
        }
        match slot {
            true => self
                .sides
                .slot_saved(buffer, &before, &buf.text, &page_id()),
            false => self
                .sides
                .page_saved(buffer, &buf.text, self.world.synced_text(), &page_id()),
        }
        if !slot {
            self.back_unshown
                .retain(|id| !super::format::has_id(&before, id.id()));
            for (id, shown) in super::sides::typed_into_brought_back(
                &buf.text,
                &buf.read,
                &before,
                &Rows::of_store(&self.world.store, &page_id()),
                &self.back_unshown,
            ) {
                self.world.counts.add(
                    "a program types a value into a line without its id that only the store has",
                );
                self.sides.typed_shown(id, shown);
            }
        }
        if slot
            && let (Ok(old), Ok(new)) = (read_outline(into), read_outline(&buf.text))
            && old.title != new.title
        {
            self.title_copies
                .retain(|title| Some(title) != old.title.as_ref());
            // Both sides changed it from the old text of the slot: Holon
            // stands.
            let there = Rows::of_store(&self.world.store, &page_id()).title;
            if there != old.title && there != new.title {
                self.sides.file.title = title_before;
                self.title_copies.extend(new.title);
            }
        }
        let file = match slot {
            true => Into::Slot { inode: buf.inode },
            false => Into::Page,
        };
        if slot {
            for word in buf.typed_beside_taken_id() {
                self.world.counts.add(BARE_BESIDE_ITS_LINE);
                let copies = self.ledger.copies.entry(word).or_default();
                *copies = (*copies).max(1);
            }
        }
        if slot {
            let old = self.world.disk.inodes[&buf.inode].came_off.as_deref();
            for word in Buffer::bare_lines_of_another_number(old.unwrap_or_default(), &buf.text) {
                self.world.counts.add(BARE_OF_ANOTHER_NUMBER);
                let copies = self.ledger.copies.entry(word).or_default();
                *copies = (*copies).max(1);
            }
            let store = Rows::of_store(&self.world.store, &page_id());
            for word in Buffer::copy_that_takes_the_id(old.unwrap_or_default(), &buf.text, &store) {
                self.world.counts.add(COPY_TAKES_THE_ID);
                let copies = self.ledger.copies.entry(word).or_default();
                *copies = (*copies).max(1);
            }
        }
        if file == Into::Page {
            let mut bare = self.last_saves.bare_in_slot_too(buf);
            bare.extend(self.last_saves.new_line_moved(buf));
            if !bare.is_empty() {
                self.world
                    .counts
                    .add("a program saves a line without its id into its slot, then into the page");
            }
            let with_id = self.last_saves.id_only_in_slot(buf);
            if !with_id.is_empty() {
                self.world.counts.add(BARE_ONLY_IN_PAGE);
            }
            for word in bare.union(&with_id) {
                let more = self.ledger.one_more_than_shown(word, &buf.text);
                allows.twice.extend(vec![word.clone(); more]);
            }
            let now = Rows::of_store(&self.world.store, &page_id());
            for word in buf.bare_line_changed_by_both(&now) {
                self.world.counts.add(BARE_CHANGED_BY_BOTH);
                *self.ledger.copies.entry(word.clone()).or_default() += 1;
                allows.twice.push(word);
            }
            // When a write of Holon takes this text off into a slot, the line
            // of the last sync stands beside the changed one.
            let changed: BTreeSet<String> = (self.world.synced_texts().iter())
                .flat_map(|old| {
                    Buffer::changed_line_without_its_id(old, &buf.text, &[&buf.opened, &buf.read])
                })
                .collect();
            for word in changed {
                let copies = self.ledger.copies.entry(word.clone()).or_default();
                if *copies == 0 {
                    *copies = 1;
                    self.world.counts.add(CHANGED_BESIDE_ITS_ID);
                    allows.twice.push(word);
                }
            }
        }
        self.last_saves.saved_in_step(
            file,
            buf,
            &before,
            &unwritten,
            &store_words(&self.world.store, &page_id()),
            &in_step(self.world.synced_texts(), &self.world.store),
        );
        (self.last_saves).typed_over_before(self.ledger.typed_over_in_holon());
        if !slot {
            self.todo_line_gone = super::org::todo_line(&buf.text).is_none();
            match (has_title_line(&before), has_title_line(&buf.text)) {
                (_, Ok(true)) => self.title_line_gone = false,
                (Ok(true), Ok(false)) => self.title_line_gone = true,
                _ => {}
            }
        }
        let read = std::mem::replace(&mut buf.read, buf.text.clone());
        if !slot {
            let texts = [before, read, buf.text.clone()];
            self.remember_page_save(buffer, texts, sides_before, allows);
        } else {
            self.old_buffer_conflict |= allows.old_buffer;
            self.copy_allowed = allows.copy.or(self.copy_allowed);
        }
        self.typed_file = true;
        self.forgotten = None;
        if self.world.first_taken {
            self.older_edits.clear();
            self.older_values.clear();
        }
        self.edit_without_base();
    }

    pub fn starts_without_base(&self) -> Option<&'static str> {
        let known = |r: &FileRecord| matches!(&r.base, Base::Known { text, .. } if read_outline(text).is_ok());
        if self.world.disk.text(FILE).is_none() || self.world.records.disk.files.iter().any(known) {
            return None;
        }
        Some(if self.world.store.mem.is_live(&page_id()) {
            NO_BASE
        } else {
            "a page that only the file had, before its first good take-in"
        })
    }

    /// At a start of the process. Without a base nobody knows that a line of
    /// the store stood in the file, so its deletion there is no deletion.
    pub fn know_the_base(&mut self) {
        self.no_base_yet = self.starts_without_base();
        if self.world.read_first {
            self.saved_without_base = None;
        }
        let no_base = planted_faults::fault!(
            "holon-file-sync::judge-a-file-without-a-base-deletes-a-line",
            self.no_base_yet == Some(NO_BASE),
            false
        );
        if no_base {
            self.older_only = Rows::of_store(&self.world.store, &page_id()).values();
        } else {
            let base = self.saved_base();
            super::rest::not_in_base(&mut self.older_only, &base);
        }
    }

    /// Before the first take-in of the page nobody knows what an edit changed.
    pub fn edit_without_base(&mut self) {
        if let Some(why) = self.no_base_yet
            && !self.world.first_taken
            && self.world.store.mem.is_live(&page_id())
        {
            self.no_old_text.get_or_insert(why);
        }
    }

    fn remember_page_save(
        &mut self,
        buffer: usize,
        texts: [String; 3],
        before: Touched,
        allows: Allows,
    ) {
        self.page_saves.push(PageSave {
            texts,
            buffer,
            looks: self.world.page_looks,
            save: self.last_saves.last(),
            before,
            after: self.sides.file.clone(),
            by: self.ledger.by,
            allows,
        });
        if planted_faults::fault!(
            "holon-file-sync::world-records-that-go-back-change-no-last-sync",
            self.records_went_back,
            false
        ) {
            self.saved_beside_older_records();
        }
        self.allow_new_lines_twice();
    }

    /// The slot and the page of a program have a new line in another form
    ///: it can stand once more. Runs after each page save and
    /// after each deletion in Holon.
    fn allow_new_lines_twice(&mut self) {
        let now = Rows::of_store(&self.world.store, &page_id());
        for (what, words) in [
            (
                NEW_LINE_OF_TWO_LENGTHS,
                self.last_saves.new_line_of_two_lengths(),
            ),
            (
                NEW_LINE_BELOW_A_DELETED,
                self.last_saves.new_line_below_a_deleted(&now),
            ),
        ] {
            for (at, word) in words {
                let copies = self.ledger.copies.entry(word.clone()).or_default();
                if *copies == 0
                    && let Some(save) = self.page_saves.iter_mut().find(|s| s.save == at)
                {
                    *copies = 1;
                    save.allows.twice.push(word);
                    self.world.counts.add(what);
                }
            }
        }
    }

    /// `saves`: the texts and numbers of the page saves before the crash that
    /// lost the last commits of the records.
    fn beside_older_records(&mut self, saves: &[([BTreeSet<String>; 3], u64)]) {
        let (Some(Base::Known { text, .. }), _) =
            base_of_page(&self.world.records.disk, &self.world.file)
        else {
            return;
        };
        let records = words_in(text);
        let store = store_words(&self.world.store, &page_id());
        let file = words_in(&self.file_text());
        self.windows_put_back([&records, &store, &file], saves);
        let ahead = store.difference(&records).cloned();
        self.ahead_of_records.extend(ahead);
    }

    /// `texts`: the words of the records, of the store and of the file.
    fn windows_put_back(
        &mut self,
        texts: [&BTreeSet<String>; 3],
        saves: &[([BTreeSet<String>; 3], u64)],
    ) {
        for (word, by) in put_back_by_windows(texts, saves) {
            let word = BTreeSet::from([word]);
            if self.ledger.unread_put_back_goes(&word, &by) > 0 {
                self.world.counts.add(WINDOW_BESIDE_OLD_RECORDS);
            }
        }
    }

    /// [`Self::beside_older_records`] for a save after the crash.
    fn saved_beside_older_records(&mut self) {
        let save = self.page_saves.last().expect("a save");
        let save = (save.texts.each_ref().map(|text| words_in(text)), save.by);
        let (base, _) = base_of_page(&self.world.records.disk, &self.world.file);
        let Some(Base::Known { text, .. }) = base else {
            return;
        };
        let records = words_in(text);
        let store = store_words(&self.world.store, &page_id());
        let file = save.0[2].clone();
        self.windows_put_back([&records, &store, &file], &[save]);
    }

    /// The text of this save is gone, and the core never got it: nobody can
    /// expect it at rest, and it explains nothing.
    fn never_seen(&mut self, save: PageSave) {
        self.world
            .counts
            .add("a saved text goes away before Holon can read it");
        self.sides.file.take_back(&save.before, &save.after);
        self.sides.places.not_judged = Some("a save that nobody read");
        self.sides.sure_gone.clear();
        // What a later save changed too stands.
        for later in self.page_saves.iter().filter(|s| s.save > save.save) {
            let [replaced, read, wrote] = &later.texts;
            self.sides.saved(replaced, read, wrote, &page_id(), false);
            let synced = self.world.synced_text();
            self.sides.old_window(read, wrote, synced, &page_id());
        }
        self.last_saves.forget(save.save);
        self.ledger.take_back(save.by);
        self.overs.take_back(save.by);
        self.over_old.1.retain(|(by, _)| *by != save.by);
        for word in &save.allows.twice {
            *self.ledger.copies.get_mut(word).unwrap() -= 1;
        }
        for id in &save.allows.dropped {
            if !self
                .page_saves
                .iter()
                .any(|s| s.allows.dropped.contains(id))
            {
                self.dropped.remove(id);
            }
        }
        for one in &save.allows.over_part {
            let at = self.sides.over_part.iter().position(|o| o == one);
            self.sides
                .over_part
                .remove(at.expect("a value of this save"));
        }
    }

    /// The text of this save never comes into the page: its first half took the
    /// lines out and wrote none.
    fn first_half_undone(&mut self, buffer: usize) {
        if let Some(at) = self.page_saves.iter().rposition(|s| s.buffer == buffer) {
            let save = self.page_saves.remove(at);
            self.never_seen(save);
        }
    }

    /// `text` comes to the page again while the job of the answer that put it
    /// aside runs; `waits`: a job of it ended, and the page still has the text
    /// of the answer.
    fn put_aside_again(&mut self, text: &str, waits: bool) {
        let record = self.saved_text();
        let job_runs = waits
            || self
                .at_answer
                .as_ref()
                .is_some_and(|a| a.1 == self.world.answers_ended);
        if job_runs && self.discarded.as_deref() == Some(text) {
            self.world
                .counts
                .add("a text that an answer put aside is saved again before the end of its job");
            // Words of the last sync went because Holon changed them.
            let base = self.world.base_text("", &BTreeSet::new());
            self.discarded_again = words_without_a_sync(text, &base, &record, &self.ledger);
            if words_in(text).difference(&words_in(&base)).count() > self.discarded_again.len() {
                self.world.counts.add(ONLY_THE_RECORD_HAS_IT);
            }
            if self.discarded_again.is_empty() {
                self.world
                    .counts
                    .add("a text that an answer put aside has only words of the last sync");
            }
            self.expect = None;
        }
    }

    /// The page has the text that it had at the answer.
    fn answer_had_no_effect(&self) -> bool {
        let text = self.file_text();
        (self.at_answer.as_ref()).is_some_and(|((file, _), ..)| *file == text)
    }

    /// A program writes `read`, unchanged since its open (`opened`), and it
    /// is the saved base of an open write of the page.
    fn open_base_again(&self, read: &str, opened: &str) -> bool {
        let mut files = self.world.records.disk.files.iter();
        let record = files.find(|r| r.file == self.world.file);
        let base = record.and_then(|r| match &r.base {
            Base::Known { text, .. } if r.open_write.is_some() => Some(&**text),
            _ => None,
        });
        unchanged_open_base(base, read, opened)
    }

    pub fn finish(&mut self, buffer: usize) {
        self.ledger.save_begins();
        self.second_half(buffer);
        self.ledger.by = 0;
    }

    /// A program that had read `read` saves `saved`. A write of Holon can have
    /// taken the page off its path.
    fn saved_at_free_path(&mut self, read: &str, saved: &str) {
        let (off, limit) = match (self.world.page_off(), &self.person_deleted) {
            (None, Some(deleted)) => (deleted.clone(), OLD_TEXT_AFTER_DELETED_FILE),
            (off, _) => (words_in(off.unwrap_or_default()), OLD_TEXT_AT_FREE_PATH),
        };
        let off: Vec<_> = off.into_iter().collect();
        if self.ledger.overwritten(&off, read, saved) {
            self.world.counts.add(limit);
        }
    }

    /// Holon's write took the page off its path, and a window that never read
    /// the ids saves its text there: the lines that the person typed over.
    fn typed_over_off_path(&mut self, read: &str, saved: &str) {
        let off = self.world.page_off().unwrap_or_default();
        let Some(off) = Rows::of_text(off, &page_id()) else {
            return;
        };
        let over = |id: &&EntityUri| over_without_id(off.text_of(id), read, saved).is_some();
        let over: Vec<_> = off.ids().filter(over).cloned().collect();
        if planted_faults::fault!(
            "holon-file-sync::judge-asks-for-a-line-typed-over-without-its-id-off-the-path",
            !over.is_empty(),
            false
        ) {
            self.world.counts.add(OVER_OFF_PATH);
            self.sides.places.typed_over.extend(over);
        }
    }

    /// The slot has `into`, whose kept copy the disk did not write, and this
    /// program saves over it before the next try (KEEPFAILED1987).
    fn keep_failed_then_saved(&mut self, buffer: usize, into: &str) {
        let trying = |c: &Call| matches!(c, Call::Keep(copy, _) if *copy.text == *into);
        if !self.world.keep_failed.contains(into) || self.world.hub.any_open(trying) {
            return;
        }
        let there = Vec::from_iter(words_in(into));
        let buf = self.buffers[buffer].as_ref().unwrap();
        if self.ledger.overwritten(&there, &buf.read, &buf.text) {
            self.world.counts.add(KEEP_FAILED_THEN_SAVED);
        }
    }

    /// The write of a program ended inside a word that the store does not have.
    fn word_cut_off(&mut self, whole: &str, cut: &str) {
        let mut off = words_in(whole);
        let store = store_words(&self.world.store, &page_id());
        off.retain(|w| !store.contains(w) && !words_in(cut).contains(w));
        self.cut_off.extend(off);
    }

    /// At rest: the words that a cut write took, and that no later write of the
    /// page had whole.
    pub fn excuse_cut_off(&mut self) {
        let store = store_words(&self.world.store, &page_id());
        let lost = &self.world.disk.cut_lost;
        self.cut_off
            .retain(|w| lost.contains(w) && !store.contains(w));
        if !self.cut_off.is_empty() {
            self.world.counts.add(WORD_CUT_OFF);
        }
        self.ledger
            .excuse(self.cut_off.iter().cloned(), Why::Removed);
    }

    /// The first half emptied the file over words of other programs that Holon
    /// never read, and the second half goes into another file.
    fn first_half_undone_over_others(&mut self, buffer: usize) {
        let mut saves = self.page_saves.iter().rev();
        let looks = saves.find(|s| s.buffer == buffer).map(|s| s.looks);
        let page = self.file_text();
        let others: Vec<String> = (self.page_saves.iter())
            .filter(|s| s.buffer != buffer && Some(s.looks) == looks)
            .flat_map(|s| unread_of_other(&s.texts, &self.before_half[buffer], &page))
            .filter(|w| self.ledger.words.contains_key(w))
            .collect();
        self.first_half_undone(buffer);
        if self.ledger.overwritten(&others, "", "") {
            self.world.counts.add(OTHER_WORD_EMPTIED);
        }
    }

    fn second_half(&mut self, buffer: usize) {
        let Some(how) = self.half[buffer].take() else {
            return;
        };
        let waits = self.answer_had_no_effect();
        let back = std::mem::take(&mut self.back_in_half[buffer]);
        let half_gone = std::mem::take(&mut self.half_gone[buffer]);
        let buf = self.buffers[buffer].as_mut().unwrap();
        self.ledger.old_window.second_half(&buf.read);
        if how != SaveHow::DeleteCreate && !self.world.disk.names.values().any(|i| *i == buf.inode)
        {
            // Another save took the name: the program itself loses the text.
            self.world.counts.add("late write into a removed file");
            self.world.disk.write_inode(buf.inode, &buf.read);
            if half_gone {
                return;
            }
            let mut saves = self.page_saves.iter().rev();
            let looks = saves.find(|s| s.buffer == buffer).map(|s| s.looks);
            self.first_half_undone_over_others(buffer);
            // Its saves into the file that its first half emptied, which
            // Holon never read, went with that file.
            while let Some(looks) = looks
                && let Some(at) = unread_save(
                    self.page_saves.iter().map(|s| (s.buffer, s.looks)),
                    buffer,
                    looks,
                )
            {
                self.world.counts.add(UNREAD_SAVE_GOES);
                let save = self.page_saves.remove(at);
                self.never_seen(save);
            }
            return;
        }
        let slot =
            how != SaveHow::DeleteCreate && self.world.disk.inode_of(FILE) != Some(buf.inode);
        let mut first_half = None;
        if slot {
            let mut saves = self.page_saves.iter().rev();
            first_half = saves.find(|s| s.buffer == buffer).map(|s| s.texts.clone());
            self.first_half_undone_over_others(buffer);
        }
        let buf = self.buffers[buffer].as_mut().unwrap();
        if let Some([shown, read, _]) = &first_half
            && let Some(old) = self.world.old_text_of_slot(buf.inode)
            && self
                .ledger
                .old_text_goes(shown, &old, read, &buf.read, buf.opened_at, false)
        {
            self.world.counts.add(OLD_TEXT_IN_SLOT);
        }
        if let Some([shown, read, _]) = &first_half
            && let Some(old) = self.world.old_text_of_slot(buf.inode)
        {
            let store = store_words(&self.world.store, &page_id());
            let store = store.into_iter().collect::<Vec<_>>().join(" ");
            let synced = self.world.synced_text().unwrap_or_default();
            let mut other = never_read(
                [shown, &old, synced, &store],
                [&buf.opened, read, &buf.read],
            );
            other.retain(|w| self.ledger.words[w].side == Side::Editor);
            if self.ledger.overwritten(&other, read, &buf.read) {
                self.world.counts.add(OTHER_WORD_IN_SLOT);
            }
        }
        if let Some([shown, read, _]) = &first_half
            && self.world.disk.inodes[&buf.inode].text.is_empty()
            && planted_faults::fault!(
                "holon-file-sync::judge-a-save-into-an-empty-slot-types-over-nothing",
                typed_over_before_slot(&mut self.ledger, [shown, read], &buf.read),
                false
            )
        {
            self.world.counts.add(TYPED_OVER_BEFORE_SLOT);
        }
        if how == SaveHow::DeleteCreate {
            let mut saves = self.page_saves.iter().rev();
            // Without a file its first half was no save.
            let [read, saved] = match saves.find(|s| s.buffer == buffer) {
                Some(first) => [first.texts[1].clone(), first.texts[2].clone()],
                None => [buf.opened.clone(), buf.read.clone()],
            };
            self.saved_at_free_path(&read, &saved);
        }
        let buf = self.buffers[buffer].as_mut().unwrap();
        // Another program or Holon can have saved between the two halves.
        let over = match how {
            SaveHow::DeleteCreate => self.world.disk.text(FILE).unwrap_or_default(),
            _ => &self.world.disk.inodes[&buf.inode].text,
        }
        .to_string();
        let mut compare = over.clone();
        if over.is_empty() {
            // Its own first half emptied the page and was compared then: here
            // only the words count that it puts back.
            let again = words_in(&self.before_half[buffer])
                .intersection(&words_in(&buf.read))
                .cloned()
                .collect::<Vec<_>>();
            if again.iter().any(|w| {
                self.ledger
                    .words
                    .get(w)
                    .is_some_and(|w| w.excused.is_some())
            }) {
                self.world
                    .counts
                    .add("a second half writes a word that its first half took out");
            }
            compare = again.join("\n");
        } else if slot {
            compare = lines_still_there(&over, &buf.read);
        }
        let mut known = self.world.base_text(&buf.read, &buf.typed);
        if slot {
            known.push_str(&same_lines(&over, &buf.read));
        }
        let by_core = known_by_start(&mut self.world, &self.ledger, &known, &compare, &buf.read);
        self.ledger.editor_saves(
            &compare,
            &by_core,
            &buf.read,
            &buf.read,
            &self.world.own_write(slot),
            &Saver {
                base: "",
                program: buf.program,
                opened: &buf.opened,
                opened_at: buf.opened_at,
                slot,
                slot_reads: &self.world.slot_reads,
            },
        );
        let buf = self.buffers[buffer].as_ref().unwrap();
        if how == SaveHow::DeleteCreate && self.open_base_again(&buf.read, &buf.opened) {
            // The core sees the base of its open write again: no change of the
            // file, so the deletion of Holon stands.
            let store = store_words(&self.world.store, &page_id());
            let gone: Vec<String> = words_in(&buf.read).difference(&store).cloned().collect();
            if !gone.is_empty() {
                self.world.counts.add(OLD_TEXT_IS_OPEN_BASE);
            }
            self.ledger.excuse(gone, Why::OldBuffer);
        }
        let buf = self.buffers[buffer].as_mut().unwrap();
        let replaced = if how == SaveHow::DeleteCreate && over.is_empty() {
            self.world
                .counts
                .add("a deleted and made file is compared with the page from before");
            &self.before_half[buffer]
        } else {
            &over
        };
        let sides_before = self.sides.file.clone();
        let texts = [replaced.clone(), buf.read.clone(), buf.read.clone()];
        self.sides
            .saved(replaced, &buf.read, &buf.read, &page_id(), slot);
        // A text in a slot is a second change of the file side.
        let beside = std::mem::take(&mut self.late_slot[buffer]);
        if beside {
            self.world
                .counts
                .add("a late write into a slot beside a half save");
        }
        // A line that a slot lacks is not deleted (SlotKeeps).
        self.late_in_slot |= slot;
        self.expect = text_lines(&buf.read)
            .ok()
            .filter(|_| !self.late_in_slot)
            .map(Expect::File);
        if !slot && !self.world.first_taken {
            self.older_extra = lines_not_in(&self.older_only, &buf.read);
            self.saved_without_base = save_without_base(self.no_base_yet, &self.world, &buf.read);
        }
        self.missed |= slot;
        self.world.half_saved = false;
        // What it typed between the two halves is not in this text.
        let written = Buffer {
            text: buf.read.clone(),
            ..buf.clone()
        };
        let into = match slot {
            true => Into::Slot { inode: buf.inode },
            false => Into::Page,
        };
        let slot_old = slot.then(|| self.world.old_text_of_slot(buf.inode));
        let slot_old = slot_old.flatten().unwrap_or_default();
        self.last_saves.saved_in_step(
            into,
            &written,
            &over,
            &slot_old,
            &store_words(&self.world.store, &page_id()),
            &in_step(self.world.synced_texts(), &self.world.store),
        );
        (self.last_saves).typed_over_before(self.ledger.typed_over_in_holon());
        match how {
            SaveHow::DeleteCreate => buf.inode = self.world.disk.create(FILE, &buf.read),
            _ => {
                self.world.disk.write_inode(buf.inode, &buf.read);
            }
        }
        self.world.trace.push(format!(
            "* second half of buffer {buffer} writes {:?} over {:?}",
            words_in(&buf.read),
            words_in(&over)
        ));
        if !slot {
            self.world.page_saved();
        }
        // The save that ends last gives the page its text.
        if !slot && self.doubt.as_ref().is_some_and(|d| d.text != buf.read) {
            self.doubt = InDoubt::of(&self.world, &buf.read);
        }
        if slot && self.world.disk.inodes[&buf.inode].cut {
            self.world
                .counts
                .add("a second half of a save is cut in a letter in a slot");
            self.expect = None;
        }
        if matches!(how, SaveHow::DeleteCreate | SaveHow::EmptyThenWrite) {
            let inode = self.buffers[buffer].as_ref().unwrap().inode;
            let kept = self.world.disk.inodes[&inode].text.clone();
            self.put_aside_again(&kept, waits);
        }
        if !slot {
            self.remember_page_save(buffer, texts, sides_before, Allows::default());
            // Both halves, and no other save beside them.
            if let [.., first, _] = self.page_saves.as_slice()
                && first.buffer == buffer
            {
                let from = self.page_saves.len() - 2;
                for id in back {
                    self.value_goes_with_a_save(&id, from);
                }
            }
        }
        self.touched();
    }

    /// Holon brought the line `id` back. Its value goes when one of the saves
    /// from number `from` on alone took it off the page.
    fn value_goes_with_a_save(&mut self, id: &EntityUri, from: usize) {
        let rows = |text: &str| Rows::of_text(text, &page_id());
        let store = Rows::of_store(&self.world.store, &page_id()).values();
        let (Some((_, Some(value))), Some(base), Some(page)) = (
            store.get(id),
            rows(&self.world.base_text("", &BTreeSet::new())),
            rows(self.world.disk.text(FILE).unwrap_or_default()),
        ) else {
            return;
        };
        let texts = |s: &PageSave| s.texts.each_ref().map(|t| rows(t).unwrap_or_default());
        let saves = self.page_saves[from..].iter().map(|s| (s.by, texts(s)));
        let saves: Vec<_> = saves.collect();
        let Some((by, knew)) = value_taken_by(id, value, &saves, &base, &page) else {
            return;
        };
        let (why, count) = if knew {
            (
                Why::Removed,
                "Holon brings a line back with a value that a program took away",
            )
        } else {
            (
                Why::OldBuffer,
                "Holon brings a line back with a value that an old buffer saved over",
            )
        };
        self.world.counts.add(count);
        // It goes with that save.
        let of_step = std::mem::replace(&mut self.ledger.by, by);
        self.ledger.excuse(words_in(value), why);
        self.ledger.by = of_step;
    }

    /// `false`: the step found nothing to do.
    pub fn act(&mut self, action: &Action) -> bool {
        self.trace_texts();
        let at = self.world.trace.len();
        self.world.trace.push(format!("* {action:?}"));
        let page_gone = self.world.page_is_deleted();
        let did = self.carry_out(action);
        if matches!(
            action,
            Action::Answer { .. }
                | Action::DamagePage { .. }
                | Action::DamageRows(_)
                | Action::DeleteFile
                | Action::FolderGone
        ) {
            self.sides.sure_gone.clear();
            // The file alone takes no place out of Holon; with the page, all of
            // them go.
            if did && (page_gone || !matches!(action, Action::DeleteFile)) {
                self.sides.places.not_judged = Some("an answer or a damage");
            }
        }
        self.ledger.by = 0;
        if !did {
            self.world.trace[at].push_str(": nothing to do");
        }
        self.trace_texts();
        did
    }

    /// The texts of the store, the page and the files that came off, when one
    /// of them is new.
    pub fn trace_texts(&mut self) {
        let lines = |rows: Option<Rows>| {
            rows.map_or("not read".to_string(), |rows| {
                let lines = rows
                    .ids()
                    .map(|id| format!("{}={}", id.id(), rows.text_of(id)));
                lines.collect::<Vec<_>>().join(", ")
            })
        };
        let disk = &self.world.disk;
        let mut texts = format!(
            "    store [{}]",
            lines(Some(Rows::of_store(&self.world.store, &page_id())))
        );
        for name in std::iter::once(FILE.to_string())
            .chain(disk.slots().iter().map(|s| s.0.clone()))
            .chain(disk.names.keys().filter(|n| n.contains(".kept-")).cloned())
        {
            if let Some(text) = disk.text(&name) {
                texts.push_str(&format!(
                    "; {name} [{}]",
                    lines(Rows::of_text(text, &page_id()))
                ));
            }
        }
        if texts != self.shown_texts {
            self.world.trace.push(texts.clone());
            self.shown_texts = texts;
        }
    }

    fn carry_out(&mut self, action: &Action) -> bool {
        let did = match *action {
            Action::AtOnce => true,
            Action::Arrived => {
                let store = store_lines(&self.world.store, &page_id());
                let file = text_lines(&self.file_text());
                if file.as_ref() != Ok(&store) {
                    self.world.violations.push(format!(
                        "an edit in the file waits for a call that hangs\nstore {store:?}\nfile  {file:?}"
                    ));
                }
                true
            }
            Action::Maybe(step) => {
                self.act(step);
                // The step saw the file. Another look is one more tick, and
                // help() takes another turn than in the draw.
                if planted_faults::fault!(
                    "holon-file-sync::world-a-maybe-step-takes-two-turns",
                    false,
                    true
                ) {
                    self.see_file();
                }
                return true;
            }
            Action::Holon { op, at, other } => self.holon(op, at, other),
            Action::DeletePage => self.delete_page(),
            Action::PageBack => self.page_back(),
            Action::Open { buffer } => {
                self.finish(buffer);
                // What it saves would have no page.
                if self.world.emptied_without_record() {
                    return false;
                }
                // Org reads a drawer cut in its last line as text below the
                // headline, and the lines of this world have none.
                if is_org()
                    && (self.world.disk.is_cut(FILE) || self.world.disk.is_part(FILE))
                    && read_outline(&self.file_text()).is_err()
                {
                    return false;
                }
                let there = self.world.disk.inode_of(FILE).is_some();
                if let Some(inode) = self.world.disk.inode_of(FILE) {
                    let text = self.file_text();
                    self.buffers[buffer] = Some(Buffer {
                        read: text.clone(),
                        opened: text.clone(),
                        holon_since: BTreeSet::new(),
                        holon_values: BTreeSet::new(),
                        text,
                        undo: None,
                        opened_at: self.ledger.tick,
                        typed: BTreeSet::new(),
                        inode,
                        program: buffer,
                        read_cut: self.world.disk.is_cut(FILE),
                        cut: Vec::new(),
                    });
                }
                there
            }
            Action::Type {
                buffer,
                op,
                at,
                other,
            } => {
                let mut did = false;
                if let Some(buf) = self.buffers[buffer].as_mut() {
                    let words: Vec<String> = (0..op.words())
                        .map(|_| self.ledger.type_word(Side::Editor, false))
                        .collect();
                    let word = words.join(" ");
                    if let Some(text) = buf.edited(op, at, other, &word) {
                        let count = |t: &str| {
                            let mut n: BTreeMap<String, usize> = BTreeMap::new();
                            for w in word_list(t) {
                                *n.entry(w).or_default() += 1;
                            }
                            n
                        };
                        let before = count(&buf.text);
                        for (w, n) in count(&text) {
                            let was = before.get(&w).copied().unwrap_or(0);
                            if w != word && n > was.max(1) {
                                *self.ledger.copies.entry(w).or_default() += n - was.max(1);
                            }
                        }
                        buf.undo = Some(buf.edit(text));
                        did = true;
                    }
                }
                did
            }
            Action::Undo { buffer } => {
                if let Some(buf) = self.buffers[buffer].as_mut()
                    && let Some(undo) = buf.undo.take()
                {
                    buf.undo = Some(buf.edit(undo));
                    true
                } else {
                    false
                }
            }
            Action::Save { buffer, how } => {
                if self.buffers[buffer].is_none() {
                    return false;
                }
                self.finish(buffer);
                self.ledger.save_begins();
                self.answer_had_effect();
                let still = self.world.inbox.is_empty()
                    && self.world.hub.is_empty()
                    && self.world.core.as_ref().is_some_and(FileSync::at_rest);
                let file = self.file_text();
                // The first half of another save took these words out of the
                // file.
                let buf = self.buffers[buffer].as_ref().unwrap();
                for (other, half) in self.half.iter().enumerate() {
                    if half.is_some() {
                        let emptied = &self.buffers[other].as_ref().unwrap().read;
                        self.ledger.editor_saves(
                            emptied,
                            &self.world.base_text(&buf.text, &buf.typed),
                            &buf.read,
                            &buf.text,
                            &self.world.own_write(false),
                            &Saver {
                                base: "",
                                program: buf.program,
                                opened: &buf.opened,
                                opened_at: buf.opened_at,
                                slot: false,
                                slot_reads: &self.world.slot_reads,
                            },
                        );
                    }
                }
                let buf = self.buffers[buffer].as_ref().unwrap();
                if self.world.disk.text(FILE).is_none() {
                    // Holon took the page off its path: it shows no word that
                    // this person takes away.
                    if self.ledger.typed_over(&buf.read, &buf.read, &buf.text) {
                        self.world
                            .counts
                            .add("typed over while the page is off its path");
                    }
                    let (read, saved) = (buf.read.clone(), buf.text.clone());
                    self.saved_at_free_path(&read, &saved);
                    self.typed_over_off_path(&read, &saved);
                    self.made_page.push((buffer, [String::new(), read, saved]));
                    let buf = self.buffers[buffer].as_ref().unwrap();
                    // The core compares the text of this program with the last
                    // sync: it never read a text in between.
                    // After a removal of Holon only the saved record has it.
                    let record = match base_of_page(&self.world.records.disk, &self.world.file) {
                        (Some(Base::Known { text, .. }), _) => Some(text.to_string()),
                        _ => None,
                    };
                    let synced = self.world.synced_text().map(str::to_string);
                    let base = planted_faults::fault!(
                        "holon-file-sync::world-an-old-text-over-a-deleted-page-leaves-no-trace",
                        synced.clone().filter(|text| !text.is_empty()).or(record),
                        synced
                    );
                    if let Some(base) = base.filter(|_| self.world.page_off().is_none()) {
                        removed_at_free_path(&mut self.ledger, &base, buf);
                        if self.ledger.old_text_goes(
                            &base,
                            &base,
                            &buf.read,
                            &buf.text,
                            buf.opened_at,
                            true,
                        ) {
                            self.world.counts.add(OLD_TEXT_AFTER_DELETION);
                        }
                    }
                }
                let page_before = self.page_before(buffer, &file).0;
                self.editor_writes(buffer, &file, false);
                let buf = self.buffers[buffer].as_mut().unwrap();
                let text = buf.text.clone();
                if self.late_in_slot {
                    self.world
                        .counts
                        .add("a save after a late write into a slot");
                }
                self.expect_file(&text);
                let unchanged = self.buffers[buffer].as_ref().unwrap().opened == text;
                if unchanged && self.world.start_base_again(&text) {
                    self.world.counts.add(TEXT_OF_OLDER_RECORD);
                    self.expect = None;
                }
                let buf = self.buffers[buffer].as_mut().unwrap();
                self.doubt = InDoubt::of(&self.world, &text);
                self.before_half[buffer] = file;
                if matches!(how, SaveHow::DeleteCreate | SaveHow::EmptyThenWrite) {
                    self.emptied = (buffer, page_before);
                }
                let disk = &mut self.world.disk;
                let in_half = match how {
                    SaveHow::DeleteCreate if disk.text(FILE).is_some() => {
                        disk.remove(FILE);
                        self.world.half_saved = true;
                        self.half[buffer] = Some(how);
                        true
                    }
                    SaveHow::EmptyThenWrite if disk.text(FILE).is_some() => {
                        buf.inode = disk.inode_of(FILE).unwrap();
                        disk.write_inode(buf.inode, "");
                        self.half[buffer] = Some(how);
                        true
                    }
                    SaveHow::Rename => {
                        buf.inode = disk.create(FILE, &text);
                        false
                    }
                    _ => {
                        disk.write_in_place(FILE, &text);
                        buf.inode = disk.inode_of(FILE).unwrap();
                        false
                    }
                };
                // The text that the disk keeps, which can lack the cut end of
                // the save.
                if !in_half {
                    let kept = self.file_text();
                    self.put_aside_again(&kept, false);
                }
                self.world.page_saved();
                if self.world.disk.is_cut(FILE) {
                    self.sides.not_judged = Some(PAGE_CUT);
                    let cut = self.file_text();
                    self.sides.page_cut(&text, &cut, &page_id());
                    self.word_cut_off(&text, &cut);
                }
                self.cut_state = (still && self.world.disk.is_cut(FILE))
                    .then(|| self.at_cut())
                    .flatten();
                self.touched();
                true
            }
            Action::Finish { buffer } => {
                let half = self.half[buffer].is_some();
                self.finish(buffer);
                half
            }
            Action::Late { buffer } => {
                self.finish(buffer);
                self.ledger.save_begins();
                let Some(buf) = self.buffers[buffer].as_ref() else {
                    return false;
                };
                let (inode, text) = (buf.inode, buf.text.clone());
                let into = self.world.disk.inodes[&inode].text.clone();
                if !self.world.disk.names.values().any(|i| *i == inode) {
                    // No name leads to it: the program itself loses the text.
                    self.world.counts.add("late write into a removed file");
                    self.world.disk.write_inode(inode, &text);
                    return true;
                }
                let slot = self.world.disk.inode_of(FILE) != Some(inode);
                if !slot {
                    let buf = self.buffers[buffer].as_ref().unwrap();
                    for (other, _) in self
                        .half
                        .iter()
                        .enumerate()
                        .filter(|(_, half)| half.is_some())
                    {
                        if self
                            .ledger
                            .typed_over(&self.before_half[other], &buf.read, &buf.text)
                        {
                            self.world
                                .counts
                                .add("typed over in a late write beside a half save");
                        }
                    }
                }
                if slot {
                    self.keep_failed_then_saved(buffer, &into);
                }
                let old_text_broken = read_outline(&into).is_err() && into != text;
                self.editor_writes(buffer, &into, slot);
                self.world.disk.write_inode(inode, &text);
                self.world.saved_since_removal |= !slot;
                let in_page = self.world.disk.inode_of(FILE) == Some(inode);
                let cut = self.world.disk.is_cut(FILE);
                if in_page {
                    let world = &mut self.world;
                    let unread = world.unread_text();
                    let saved = &world.records.disk;
                    world.removal.page_saved(saved, &world.file, unread);
                }
                if in_page && cut {
                    self.sides.not_judged = Some(PAGE_CUT);
                    let cut = self.file_text();
                    self.sides.page_cut(&text, &cut, &page_id());
                    self.word_cut_off(&text, &cut);
                }
                for (beside, half) in self.late_slot.iter_mut().zip(&self.half) {
                    *beside |= !in_page && half.is_some();
                }
                self.late_in_slot |= !in_page;
                let page = self.file_text();
                if let Some(cut) = self.cut_state.as_mut().filter(|_| in_page) {
                    cut.sides.0 = page;
                }
                if !in_page {
                    if self.cut_state.take().is_some() {
                        self.world
                            .counts
                            .add("a late write into a slot beside a page cut in a letter");
                    }
                    if read_outline(&text).is_err() {
                        self.copy_allowed = Some("a slot text that does not parse");
                    } else if old_text_broken && text != self.file_text() {
                        self.copy_allowed = Some("the old text of a slot does not parse");
                    } else if self.world.disk.inodes[&inode].cut {
                        self.copy_allowed = Some("a slot text cut in a letter");
                        self.sides.not_judged = self.copy_allowed;
                    } else if self.buffers[buffer].as_ref().unwrap().read_cut {
                        self.world
                            .counts
                            .add("a buffer that read a cut page is saved into a slot");
                    }
                }
                self.world.counts.add(if in_page {
                    "late write into the page"
                } else {
                    "late write into a slot"
                });
                self.expect = None;
                self.missed = true;
                true
            }
            Action::DeleteFile => {
                let file = self.world.file.clone();
                let open = self
                    .world
                    .hub
                    .any_open(|c| matches!(c, Call::Change(change, _) if *change.path() == file));
                let page_gone = self.world.page_is_deleted();
                let did = (open || page_gone || self.page_asks())
                    && !self.world.disk.folder_gone
                    && self.world.disk.text(FILE).is_some();
                if did {
                    let shown = Rows::of_text(&self.file_text(), &page_id());
                    let store = Rows::of_store(&self.world.store, &page_id());
                    let new = shown.iter().flat_map(Rows::ids).filter(|id| !store.has(id));
                    let new = Vec::from_iter(new.cloned());
                    if !new.is_empty() {
                        self.world
                            .counts
                            .add(super::page_deleted::LINE_GOES_WITH_FILE);
                    }
                    self.sides.file.gone.extend(new);
                    let file = words_in(&self.file_text());
                    let before = std::mem::take(&mut self.discarded_again);
                    let stays = super::no_file::put_aside_and_not_in(&before, &file);
                    if stays != before {
                        self.world
                            .counts
                            .add(super::page_deleted::ANSWERED_TEXT_GOES);
                    }
                    self.discarded_again = stays;
                    let store = store_words(&self.world.store, &page_id());
                    let gone = super::excused::only_in_file(&self.file_text(), &store);
                    self.ledger.excuse(gone, Why::Removed);
                    let shown = words_in(&self.file_text());
                    // `common` has only the lines with an id.
                    let bare = texts_without_id(self.world.synced_text().unwrap_or_default());
                    let synced = self.common.ids().flat_map(|id| self.common.words_of(id));
                    let synced = synced.chain(words_in(&bare.join("\n")));
                    let unread = self.world.has_unread_save();
                    let seen = super::no_file::words_that_go(shown.clone(), synced, unread);
                    if seen != shown {
                        self.world
                            .counts
                            .add(super::page_deleted::TYPED_OVER_UNREAD);
                    }
                    let of_holon = matches!(self.expect, Some(Expect::Holon(_)))
                        && !(self.sides.holon.values.keys())
                            .all(|(_, field)| *field == super::sides::Field::Text);
                    let now = Rows::of_store(&self.world.store, &page_id());
                    let no_news =
                        !of_holon && now.ids().all(|id| now.words_of(id).is_subset(&shown));
                    self.store_at_deletion = no_news.then_some(now);
                    self.person_deleted = Some(seen);
                    self.deleted_beside_write = open;
                    let slot = |c: &Call| match c {
                        Call::Change(change, slot) if *change.path() == self.world.file => {
                            Some(slot.0.clone())
                        }
                        _ => None,
                    };
                    self.slot_beside_deleted = self.world.hub.pick_open(slot).map(|(_, slot)| slot);
                    self.world.disk.remove(FILE);
                    self.world.file_deleted = page_gone;
                    self.world.file_went_at = self.world.now.awake;
                    self.world.gone_file_jobs.clear();
                    self.back_seen = None;
                    let wanted = self.expect.take();
                    let had = wanted.is_some();
                    self.expect = still_wanted(wanted, page_gone);
                    if had && self.expect.is_none() {
                        self.world.counts.add(super::page_deleted::BOTH_DELETED);
                    }
                    let away =
                        |(word, w): (&String, &Word)| w.excused.is_some().then(|| word.clone());
                    let taken: Vec<_> = self.ledger.words.iter().filter_map(away).collect();
                    let before = self.ledger.words.clone();
                    let looks = self.world.page_looks;
                    let mut emptied = BTreeSet::new();
                    while let Some(save) = self.page_saves.pop_if(|s| s.looks == looks) {
                        if self.half[save.buffer].is_some() {
                            self.half_gone[save.buffer] = true;
                            emptied.extend(words_in(&save.texts[0]));
                        }
                        self.never_seen(save);
                    }
                    let emptied = planted_faults::fault!(
                        "holon-file-sync::judge-a-half-save-keeps-the-words-of-a-deleted-file",
                        emptied,
                        BTreeSet::new()
                    );
                    // Holon reads no save again: a word that an unread save
                    // took out of this file stays away, unless the store has
                    // it.
                    let store = store_words(&self.world.store, &page_id());
                    let back = |w: &String| {
                        let word = &self.ledger.words[w];
                        word.excused.is_none() && !word.pending && !store.contains(w)
                    };
                    let taken: Vec<_> = taken.into_iter().filter(back).collect();
                    let emptied: Vec<_> = emptied.into_iter().filter(back).collect();
                    if emptied.iter().any(|w| !taken.contains(w)) {
                        self.world.counts.add(HALF_SAVE_DELETED);
                    }
                    self.ledger.excuse(emptied, Why::Removed);
                    if !taken.is_empty() {
                        self.world.counts.add(TAKEN_OUT_THEN_DELETED);
                    }
                    self.ledger.excuse(taken, Why::Removed);
                    let for_good = self.ledger.words.iter().filter(|(w, word)| {
                        word.away_only_beside_since(&before[*w]) && !store.contains(*w)
                    });
                    let for_good: Vec<_> = for_good.map(|(w, _)| w.clone()).collect();
                    if !for_good.is_empty() {
                        self.world.counts.add(TAKEN_OUT_FOR_GOOD);
                    }
                    self.ledger.excuse(for_good, Why::Removed);
                    self.deleted_in = self
                        .world
                        .hub
                        .open_ids()
                        .into_iter()
                        .find(|&id| self.world.open_kind_of(id) == Kind::Change);
                    self.world.counts.add(if open {
                        "user deletes the file while a write is open"
                    } else {
                        "user deletes the file of a page that Holon deleted"
                    });
                    self.touched();
                }
                did
            }
            Action::Deliver { at, double } => {
                let some = !self.world.inbox.is_empty();
                if some {
                    let at = at % self.world.inbox.len();
                    self.world.deliver(at, double);
                }
                some
            }
            Action::Lose { at } => {
                let some = !self.world.inbox.is_empty();
                if !self.world.inbox.is_empty() {
                    let lost = self.world.inbox.remove(at % self.world.inbox.len());
                    self.world.counts.add("event lost");
                    match lost {
                        // The feed itself says that it began again.
                        Outside::Store(_) | Outside::FeedRestarted => {
                            self.world.inbox.push(Outside::FeedRestarted)
                        }
                        _ => self.missed = true,
                    }
                }
                some
            }
            Action::WatchLost => {
                self.world.inbox.push(Outside::WatchLost);
                true
            }
            Action::Release { at, fault } => {
                let mut free = self.world.free_ids();
                if fault == Fault::Before {
                    free.extend(self.world.waiting_saves());
                }
                if !free.is_empty() {
                    self.release(free[at % free.len()], fault);
                }
                !free.is_empty()
            }
            Action::ReleaseKind { kind, fault } => {
                let open = self.world.run_until(kind);
                if open {
                    let id = self
                        .world
                        .free_ids()
                        .into_iter()
                        .find(|&id| self.world.open_kind_of(id) == kind)
                        .unwrap();
                    self.release(id, fault);
                }
                open
            }
            Action::CutSlots => {
                self.world.disk.cut_next = true;
                true
            }
            Action::Odd(odd) => {
                let disk = &mut self.world.disk;
                match odd {
                    Odd::SecondName => disk.link_files(),
                    Odd::Planted => assert!(disk.plant(), "no slot has a file"),
                    Odd::NotStill => disk.not_still = true,
                    Odd::PartUnreadable => disk.part_unreadable = true,
                    Odd::PageOpen => disk.page_open = true,
                }
                self.slow |= odd != Odd::PageOpen;
                self.world.counts.add(format!("disk {odd:?}"));
                true
            }
            Action::Settle => {
                if let Err(e) = self.settle() {
                    self.world.violations.push(e);
                } else if !self.missed
                    && !self.slow
                    && !self.world.new_empty_page
                    && let Err(e) = self.check_cut()
                {
                    self.world.violations.push(e);
                }
                self.remember_questions();
                true
            }
            Action::EndLate { at } => {
                let some = !self.world.parked.is_empty();
                self.world.end_late(at);
                some
            }
            Action::Stop => {
                self.stop();
                true
            }
            Action::Answer {
                at,
                pick,
                agent,
                old,
            } => self.answer(at, pick, agent, old),
            Action::Close { at } => self.close(at),
            Action::CloseCopy { at } => self.close_copy(at),
            Action::RunUntil(kind) => self.world.run_until(kind),
            Action::Crash { back } => {
                let older = back == 0 || !self.world.store.older.is_empty();
                self.crash(back);
                older
            }
            Action::CrashOldRecords { commits } => {
                let lost = self.world.records.lose(commits);
                if lost {
                    let base = base_of_page(&self.world.records.disk, &self.world.file).0;
                    if let Some(Base::Known { text, .. }) = base {
                        self.ledger.records_went_back(words_in(text));
                    }
                    // A close stays when an older commit had it.
                    let rows = &self.world.records.disk.kept;
                    self.closed_copies.retain(|at, _| {
                        rows.iter()
                            .any(|row| row.at.as_str() == at && row.dismissed)
                    });
                    let off = self.world.disk.page_off(FILE);
                    self.taken_off_unrecorded = off.map(str::to_string);
                    let deleted = self.world.page_is_deleted();
                    let saved = &self.world.records.disk;
                    let file = &self.world.file;
                    if self.world.removal.records_lost(saved, file, deleted) {
                        self.world.counts.add(super::page_deleted::NOTHING_NAMES_IT);
                    }
                    self.world.counts.add("the records go back at a crash");
                }
                let saves = self.page_saves.iter();
                let saves: Vec<_> = saves
                    .map(|s| (s.texts.each_ref().map(|text| words_in(text)), s.by))
                    .collect();
                self.crash(0);
                self.records_went_back |= lost;
                if lost {
                    self.beside_older_records(&saves);
                    self.lines_not_in_old_base();
                }
                lost
            }
            Action::FolderGone => {
                // The file would be gone without a write that ended.
                let open = self.world.hub.open_ids();
                let deleted = self.deleted_in.is_some_and(|id| open.contains(&id));
                self.world.disk.folder_gone |= !deleted;
                !deleted
            }
            Action::DamagePage { at, lines_gone } => {
                if !self.world.store.mem.is_live(&page_id()) {
                    return false;
                }
                let lines = self.world.store.mem.subtree(&page_id());
                let whole = self.world.store.damage.is_none();
                let block = whole.then(|| lines[at % lines.len()].block.id.clone());
                if block.is_some()
                    && self
                        .at_answer
                        .as_ref()
                        .is_some_and(|a| a.1 == self.world.answers_ended)
                    && self.answered.take().is_some()
                {
                    // This answer has no effect.
                    self.answer_waits = true;
                    self.world
                        .counts
                        .add("a page is damaged before the job of an answer ends");
                }
                self.world
                    .set_damage(block.map(|block| Damage { block, lines_gone }));
                self.page_was_damaged = true;
                true
            }
            Action::DamageRows(rows) => {
                self.world.records.disk.damaged = damaged_rows(rows);
                true
            }
            Action::Advance { ms } => {
                self.world.advance(Duration::from_millis(ms));
                if self
                    .world
                    .core
                    .as_ref()
                    .and_then(FileSync::next_due)
                    .is_some_and(|due| due <= self.world.now.awake)
                {
                    self.world.step(Event::Due);
                }
                true
            }
            Action::Sleep { ms } => {
                self.world.sleep(Duration::from_millis(ms));
                true
            }
            Action::Lines(expect) => {
                let rows = Rows::of_store(&self.world.store, &page_id());
                let now: Vec<&str> = rows
                    .ids()
                    .map(|id| id.id())
                    .filter(|id| id.len() == 2 && id.starts_with('l'))
                    .collect();
                if now != expect {
                    let v = format!(
                        "the lines of the start: expected {expect:?}, the page has {now:?}"
                    );
                    self.world.violations.push(v);
                }
                true
            }
            Action::Pass { ms } => {
                self.world.pass(Duration::from_millis(ms));
                true
            }
            Action::Rest => true,
            Action::Extra(ref extra) => self.extra(extra),
        };
        self.synced_ended();
        self.see_file();
        did
    }

    /// After each step: the text of the file, empty without a file.
    pub fn see_file(&mut self) -> String {
        let text = self.file_text();
        self.ledger.saw_file(&text);
        self.world.told_lines_back();
        let file = self.world.disk.text(FILE);
        if let Some(file) = file.and_then(|file| Rows::of_old_text(file, &page_id())) {
            let store = Rows::of_store(&self.world.store, &page_id());
            if store.heads() == file.heads() {
                self.common_heads = store.heads().clone();
            }
            if !store.new_to(&file) && !file.new_to(&store) {
                self.common = store;
            }
        }
        text
    }

    pub fn synced_ended(&mut self) {
        let ended = std::mem::take(&mut self.world.synced_ended);
        self.ledger.synced_ended(ended);
    }

    fn release(&mut self, id: u64, fault: Fault) {
        // The file would be gone without an open write.
        let nothing_done = matches!(fault, Fault::Before | Fault::Never);
        let fault = if self.deleted_in == Some(id) && nothing_done {
            Fault::None
        } else {
            fault
        };
        if fault != Fault::None {
            self.faults += 1;
            self.slow |= matches!(fault, Fault::Hang | Fault::Late);
            let kind = self.world.open_kind_of(id);
            self.failed.insert(kind);
            let refuses = refuses_a_text(kind);
            self.never |= fault == Fault::Never && (refuses || kind == Kind::FreeSlot);
            self.refuses |= fault == Fault::Never && refuses;
        }
        if self.never {
            self.sides.not_judged = Some(why_never(self.refuses, self.sides.not_judged));
        }
        self.world.release(id, fault);
    }

    pub fn holon(&mut self, op: HolonOp, at: usize, other: usize) -> bool {
        let w = &mut self.world;
        if !w.store.mem.is_live(&page_id()) {
            return false;
        }
        let hidden = matches!(op, HolonOp::SetHidden | HolonOp::PagePlain);
        let words: Vec<String> = (0..op.words())
            .map(|_| self.ledger.type_word(Side::Holon, hidden))
            .collect();
        let word = words.join(" ");
        let Some(writes) = holon_writes(&w.store, &page_id(), op, at, other, &word) else {
            return false;
        };
        self.holon_changes(op, writes)
    }

    /// Holon deletes the page with all its lines.
    fn delete_page(&mut self) -> bool {
        let w = &mut self.world;
        if !w.store.mem.is_live(&page_id()) {
            return false;
        }
        self.page_deleted = Some(w.store.mem.subtree(&page_id()));
        self.sides
            .places
            .page_deleted(w.disk.names.keys().filter_map(|n| w.disk.text(n)));
        w.removal_ran = false;
        w.saved_since_removal = w.has_unread_save() || w.has_unread_slot();
        if !w.saved_since_removal && w.is_ahead_of_older_records() {
            w.saved_since_removal = true;
            w.counts.add(super::page_deleted::AHEAD_OF_RECORDS);
        }
        w.removal.page_deleted();
        (self.saved_at_deletion, self.return_saved) = (w.store.older.len(), false);
        (w.deletion_seen, w.sight_lost) = (false, false);
        self.back_seen = None;
        self.plain_gone = !self.plain.is_empty();
        w.last_sync_saved = None;
        self.holon_changes(HolonOp::Delete, vec![BlockWrite::Delete(page_id())])
    }

    /// The user undoes the deletion of the page.
    fn page_back(&mut self) -> bool {
        if self.world.store.mem.is_live(&page_id()) {
            return false;
        }
        let Some(blocks) = self.page_deleted.take() else {
            return false;
        };
        let create = |block| BlockWrite::Create {
            block: Box::new(block),
            moved_from: None,
        };
        self.world.counts.add(super::page_deleted::CAME_BACK);
        self.back_seen = Some(self.world.deletion_seen);
        let read = self.world.start_read.take();
        self.start_decided = read.filter(|_| self.restarted).unwrap_or_default();
        self.holon_changes(HolonOp::BringBack, blocks.into_iter().map(create).collect())
    }

    /// The user edits the store in Holon.
    fn holon_changes(&mut self, op: HolonOp, writes: Vec<BlockWrite>) -> bool {
        let w = &mut self.world;
        let before = store_words(&w.store, &page_id());
        let old = Rows::of_store(&w.store, &page_id());
        let was = store_full(&w.store, &page_id());
        let lived = w.store.mem.is_live(&page_id());
        let landed = w.store.change(&[], &writes);
        if !matches!(landed, Applied::Done(_)) {
            // A move below its own child: the store refuses it, nothing
            // changed.
            assert!(
                op == HolonOp::MoveUnder,
                "a user edit in Holon lands: {landed:?}"
            );
            return false;
        }
        self.title_line_gone &= op != HolonOp::Title;
        for write in writes.iter().filter(|_| is_org()) {
            match write {
                BlockWrite::SetField {
                    block,
                    field,
                    value,
                } if *block == page_id() => {
                    let key = match field {
                        BlockWriteField::TaskState => STATE,
                        BlockWriteField::Property(key) if PLAIN.contains(&key.as_str()) => {
                            key.as_str()
                        }
                        _ => continue,
                    };
                    match value {
                        Some(value) => _ = self.plain.insert(key.into(), value.clone()),
                        None => _ = self.plain.remove(key),
                    }
                }
                BlockWrite::Create { block, .. } if block.block.id == page_id() => {
                    self.plain = page_plain(&block.block);
                    self.plain_gone = false;
                }
                _ => {}
            }
        }
        let after = store_words(&w.store, &page_id());
        let new = Rows::of_store(&w.store, &page_id());
        let is = store_full(&w.store, &page_id());
        // The page can go and come back between the move and the rest.
        let lives = lived && w.store.mem.is_live(&page_id());
        if super::rest::only_moved(&was, &is) {
            self.before_move = Some(old.clone());
        } else if lives && !old.ids().eq(new.ids()) {
            self.before_move = None;
        }
        let typed_over = typed_over_last(&mut self.unread_held, &old, &new);
        if !typed_over.is_empty() {
            self.world.counts.add(UNREAD_LINE_TYPED_OVER);
            self.ledger.excuse(typed_over, Why::OldBuffer);
        }
        let w = &mut self.world;
        self.sides.holon.change(&old, &new, &page_id(), false);
        self.sides.places.holon_did(&old, &new);
        let of_failed = old
            .ids()
            .filter(|id| w.new_in_failed(id, old.text_of(id)))
            .cloned()
            .collect::<Vec<_>>();
        w.failed_new_ids.extend(of_failed);
        for buf in self.buffers.iter_mut().flatten() {
            buf.holon_did(&old, &new);
        }
        if op == HolonOp::BringBack {
            for write in &writes {
                let BlockWrite::Create { block, .. } = write else {
                    unreachable!("a line comes back by a create: {write:?}")
                };
                self.block_back(block, &before, &new);
            }
        }
        let w = &mut self.world;
        if op == HolonOp::FirstText {
            let [BlockWrite::SetField { block: id, .. }] = &writes[..] else {
                unreachable!("one line gets its first text: {writes:?}")
            };
            let base = match base_of_page(&w.records.disk, &w.file).0 {
                Some(Base::Known { text, .. }) => Rows::of_text(text, &page_id()),
                _ => None,
            };
            let file = (w.disk.text(FILE)).and_then(|text| Rows::of_text(text, &page_id()));
            let as_synced = file.is_some_and(|file| !file.ids().any(|line| line == id))
                && back_as_synced(w.write_without(id), base.as_ref(), &new, id);
            let words: BTreeSet<String> = after.difference(&before).cloned().collect();
            if as_synced {
                let back = new.text_of(id).to_string();
                w.as_synced.insert(id.clone(), (words.clone(), back));
            }
            let shown = words_in(w.disk.text(FILE).unwrap_or_default());
            self.ledger.back(&words, as_synced, &w.slot_reads, &shown);
            let away = |word: &String| self.ledger.words[word].excused == Some(Why::Removed);
            if words.iter().any(away) {
                w.counts.add(RETYPED);
            }
        }
        let gone = old.gone_in(&new);
        deleted_over(&mut self.deleted_over, &self.over_shown, gone, &writes);
        for write in &writes {
            let BlockWrite::SetField { block, .. } = write else {
                continue;
            };
            let value = w.store.mem.blocks[block].properties.get(SHOWN).cloned();
            let old = self.over_shown.remove(block);
            let noted = value_over_file(old, op, value, self.sides.file_set_shown(block));
            if let Some(value) = noted {
                self.over_shown.insert(block.clone(), value);
            }
        }
        let step = Step::Holon {
            old: old.clone(),
            new: new.clone(),
            back: op == HolonOp::BringBack,
        };
        self.overs.add(0, step);
        older_deleted(&mut self.older_only, &old, &new);
        older_deleted(&mut self.older_values, &old, &new);
        older_edited(&mut self.older_only, &old, &new);
        older_edited(&mut self.older_extra, &old, &new);
        for id in old.gone_in(&new) {
            w.deleted(id, old.text_of(id));
            if !w.first_taken && self.marked_lines.contains(id) {
                self.marked_back.insert(id.clone());
            }
        }
        let record = w.records.disk.files.iter().find(|r| r.file == w.file);
        // Without a known base the first take-in reads the page itself.
        let base = match record.map(|r| &r.base) {
            Some(Base::Known { text, .. }) => &**text,
            _ => w.disk.text(FILE).unwrap_or_default(),
        };
        self.deleted_bare
            .extend(deleted_without_id(&w.store.mem, base));
        self.ledger.entered(after.difference(&before));
        self.ledger
            .holon_took_out
            .extend(before.difference(&after).cloned());
        let deleted: BTreeSet<String> =
            (old.gone_in(&new).flat_map(|id| words_in(old.text_of(id)))).collect();
        let page_gone = !w.store.mem.is_live(&page_id());
        let gone = before.difference(&after).cloned();
        let (deleted, over): (Vec<_>, Vec<_>) =
            gone.partition(|word| page_gone || deleted.contains(word));
        let bare_id = |id: &EntityUri| id.id().to_string();
        let gone_lines = old.gone_in(&new).map(bare_id);
        self.ledger.deleted_lines.extend(gone_lines);
        for id in new.gone_in(&old) {
            self.ledger.deleted_lines.remove(id.id());
        }
        self.ledger.holon_deleted(deleted);
        self.ledger.holon_typed_over(over);
        w.take_told();
        if self.no_base_yet == Some(NO_BASE)
            && !w.first_taken
            && let [BlockWrite::Move { block, .. }] = writes.as_slice()
        {
            let moved = w.store.mem.blocks[block].content.clone();
            self.moved_early.insert(moved);
        }
        if self.old_mark && !w.first_taken {
            self.no_old_text.get_or_insert(OLD_MARK);
        }
        if op == HolonOp::BringBack {
            for id in new.gone_in(&old) {
                self.value_goes_with_a_save(id, 0);
                for (back, half) in self.back_in_half.iter_mut().zip(&self.half) {
                    if half.is_some() {
                        back.insert(id.clone());
                    }
                }
            }
        }
        self.edit_without_base();
        self.allow_new_lines_twice();
        self.typed_holon = true;
        self.forgotten = None;
        self.answer_beside_edit |= self
            .at_answer
            .as_ref()
            .is_some_and(|a| a.1 == self.world.answers_ended);
        self.cut_state = None;
        self.bad |= self.bad_line().is_some();
        let now = Rows::of_store(&self.world.store, &page_id());
        let only_takes_out = self.person_deleted.is_some()
            && self.world.disk.text(FILE).is_none()
            && (self.store_at_deletion.as_ref()).is_some_and(|was| now.only_lacks(was));
        self.expect = if planted_faults::fault!(
            "holon-file-sync::world-a-deletion-of-holon-keeps-a-page-without-its-file",
            only_takes_out,
            false
        ) {
            self.world.counts.add(ONLY_TAKES_OUT);
            None
        } else {
            self.holon_expects()
        };
        true
    }

    fn lines_not_in_old_base(&mut self) {
        let (base, _) = base_of_page(&self.world.records.disk, &self.world.file);
        let Some(Base::Known { text, .. }) = base else {
            return;
        };
        let rows = |text: &str| Rows::of_text(text, &page_id());
        if let (Some(base), Some(page)) = (rows(text), self.world.disk.text(FILE).and_then(rows)) {
            self.not_in_old_base.extend(in_another_form(&base, &page));
        }
    }

    /// Holon brought this block back. `before`: the words of the page before
    /// it, `new`: the page now.
    fn block_back(&mut self, block: &StoredBlock, before: &BTreeSet<String>, new: &Rows) {
        let w = &mut self.world;
        let words: BTreeSet<String> = super::oracle::block_words(&block.block)
            .into_iter()
            .collect();
        let shown = words_in(w.disk.text(FILE).unwrap_or_default());
        let page = block.block.is_page();
        for twice in words.intersection(before).filter(|_| !page) {
            *self.ledger.copies.entry(twice.clone()).or_default() += 1;
        }
        let no_id = read_outline(w.disk.text(FILE).unwrap_or_default())
            .map(|o| {
                o.lines
                    .into_iter()
                    .filter(|l| l.id.is_none())
                    .map(|l| l.text)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for twice in words
            .intersection(&words_in(&no_id.join("\n")))
            .filter(|w| !page && !before.contains(*w))
        {
            w.counts
                .add("Holon brings a line back beside a line of the page without an id");
            *self.ledger.copies.entry(twice.clone()).or_default() += 1;
        }
        let id = &block.block.id;
        let owed = w.pasted_deleted.len();
        w.pasted_deleted.retain(|(line, _)| {
            line != id
                || planted_faults::fault!(
                    "holon-file-sync::world-a-line-that-holon-brings-back-owes-a-note",
                    false,
                    true
                )
        });
        if w.pasted_deleted.len() < owed {
            w.counts.add(BACK_BY_HOLON);
        }
        let (base, no_file) = base_of_page(&w.records.disk, &w.file);
        let record = w.records.disk.files.iter().find(|r| r.file == w.file);
        let landed = record
            .and_then(|r| r.open_write.as_ref())
            .and_then(|open| landed_text(open, |slot| w.disk.text(slot).is_some()));
        let base = match (landed, base) {
            (Some(text), _) => Rows::of_text(text, &page_id()),
            (None, Some(Base::Known { text, .. })) => Rows::of_text(text, &page_id()),
            _ => None,
        };
        if page {
            let write = w.hub.any_open(|call| matches!(call, Call::Change(..)));
            let same = page_back_as_synced(write, base.as_ref(), new);
            if same {
                w.counts.add(PAGE_BACK_AS_SYNCED);
            }
            self.ledger.back(&words, same, &w.slot_reads, &shown);
            return;
        }
        let as_synced = back_as_synced(w.write_without(id), base.as_ref(), new, id);
        if as_synced && no_file {
            w.counts.add(BACK_AS_WITHOUT_FILE);
        }
        if as_synced {
            w.counts
                .add("Holon brings a line back as the last sync has it");
        }
        if as_synced {
            let back = new.text_of(id).to_string();
            w.as_synced.insert(id.clone(), (words.clone(), back));
        }
        self.ledger.back(&words, as_synced, &w.slot_reads, &shown);
        let old = |w: &String| self.ledger.words[w].excused == Some(Why::OldBuffer);
        if words.iter().any(old) {
            w.counts.add(OLD_WINDOW_BACK);
        }
        let over = self
            .over_old
            .1
            .iter()
            .map(|(_, word)| word.clone())
            .collect();
        let bases = [self.over_old.0, w.new_bases];
        let over = super::excused::saved_over_since(&over, &words, bases);
        if !over.is_empty() {
            w.counts
                .add("Holon brings a line back that an old buffer saved over");
        }
        self.ledger.excuse(over, Why::OldBuffer);
        let id = &block.block.id;
        let base_text = w.base_text("", &BTreeSet::new());
        let base = Rows::of_text(&base_text, &page_id());
        // The second half of an open save writes its text over the page.
        let half = (0..BUFFERS)
            .filter(|b| self.half[*b].is_some())
            .filter_map(|b| self.page_saves.iter().rposition(|s| s.buffer == b))
            .max()
            .map(|at| &self.page_saves[at]);
        let half = half.and_then(|s| {
            let buf = self.buffers[s.buffer].as_ref().unwrap();
            let typed = half_over(id, new.text_of(id), &buf.opened, &buf.read)?;
            Some((typed, s.by))
        });
        let page = w.disk.text(FILE).unwrap_or_default();
        // It goes with the save whose text the page has.
        let by = self.page_saves.last().filter(|s| s.texts[2] == page);
        let by = by.map_or(0, |s| s.by);
        let saves = self.page_saves.iter().rev().map(|s| (s.buffer, &s.texts));
        let made = self.made_page.iter().rev().map(|(b, texts)| (*b, texts));
        let had_read = had_read(saves.chain(made), page);
        let typed = std::iter::once(base_text.as_str())
            .chain(had_read)
            .find_map(|read| over_without_id(new.text_of(id), read, page));
        if let Some(typed) = typed {
            w.counts.add(OVER_BEFORE_ID);
            if as_synced && no_file {
                self.sides.places.typed_over.insert(id.clone());
            }
            let over = OverSlot {
                old: new.text_of(id).to_string(),
                typed,
                back: true,
                arrived: false,
            };
            self.overs.add(by, Step::Beside(id.clone(), over));
        }
        let page = Rows::of_text(page, &page_id())
            .filter(|page| page.has(id))
            .map(|page| (page.text_of(id).to_string(), by));
        if let (Some(base), Some((typed, by))) = (base, half.or(page))
            && base.has(id)
            && base.text_of(id) == new.text_of(id)
            && typed != new.text_of(id)
        {
            let old = new.text_of(id).to_string();
            let over = OverSlot {
                old,
                typed,
                back: true,
                arrived: false,
            };
            self.overs.add(by, Step::Beside(id.clone(), over));
        }
        w.brought_back(&block.block.id);
        let page = w.disk.text(FILE).unwrap_or_default();
        if !super::format::has_id(page, block.block.id.id()) {
            self.back_unshown.insert(block.block.id.clone());
        }
    }

    /// On an older store the file has lines and values that the store lacks: an
    /// edit is a side of a conflict there, and only O1 judges it.
    pub fn holon_expects(&self) -> Option<Expect> {
        let judged = self.no_old_text.is_none() || self.world.first_taken;
        judged.then(|| Expect::Holon(store_full(&self.world.store, &page_id())))
    }
}

pub const PUT_BACK_UNSEEN: &str =
    "a program puts back a word that was away, before Holon looks at the page without it";

pub const TEXT_OF_OLDER_RECORD: &str =
    "an unchanged old text is saved that a record from before a crash has as its base";

pub const OLD_TEXT_IS_OPEN_BASE: &str = "a second half writes the unchanged text that is the base of an open write, over a deletion of Holon";

/// `base`: the saved base of a write that is open.
fn unchanged_open_base(base: Option<&str>, read: &str, opened: &str) -> bool {
    read == opened && base == Some(read)
}

#[test]
fn only_an_unchanged_text_that_is_the_base_of_an_open_write_keeps_the_deletion() {
    assert!(unchanged_open_base(Some("a"), "a", "a"));
    assert!(!unchanged_open_base(None, "a", "a"));
    assert!(!unchanged_open_base(Some("b"), "a", "a"));
    assert!(!unchanged_open_base(Some("a"), "a", "b"));
}

pub const UNREAD_SAVE_GOES: &str =
    "a save of a program that Holon never read goes with the file that the program emptied next";

pub const OTHER_WORD_EMPTIED: &str = "a program empties a file with a word of another program that Holon never read, and a third save takes the name";

/// The words that a save (page before it, read, written) brought into the page,
/// that stood there (`before`) when another program emptied it, and that the
/// `page` of now lacks.
fn unread_of_other([replaced, _, wrote]: &[String; 3], before: &str, page: &str) -> Vec<String> {
    never_read([wrote, before], [replaced, page, page])
}

/// Four texts have the word or not: the whole input space.
#[test]
fn an_emptied_word_is_unread_only_when_that_save_brought_it_and_the_page_lacks_it() {
    for bits in 0..16 {
        let [wrote, before, replaced, page] =
            [1, 2, 4, 8].map(|b| if bits & b != 0 { "- w8 w1\n" } else { "- w2\n" });
        let texts = [replaced, "", wrote].map(str::to_string);
        let words = unread_of_other(&texts, before, page);
        assert_eq!(words.contains(&"w8".to_string()), bits == 3, "{bits}");
    }
}

/// The last of the `saves` (program, looks of Holon at the page before it) of
/// `buffer` with no look between it and the first half at `looks`.
fn unread_save(
    mut saves: impl DoubleEndedIterator<Item = (usize, u64)> + ExactSizeIterator,
    buffer: usize,
    looks: u64,
) -> Option<usize> {
    saves.rposition(|s| s == (buffer, looks))
}

#[test]
fn only_a_save_of_the_same_program_without_a_look_after_it_goes_unread() {
    let saves = [(2, 3), (0, 4), (2, 4), (1, 4)];
    assert_eq!(unread_save(saves.into_iter(), 2, 4), Some(2));
    assert_eq!(unread_save(saves[..2].iter().copied(), 2, 4), None);
    assert_eq!(unread_save(saves.into_iter(), 1, 3), None);
}

/// Keeps [`Case::deleted_over`] after an act of Holon that took the lines
/// `gone` off the page: a line goes also with the line above it. A later value
/// of the line is a new one.
fn deleted_over<'a>(
    deleted: &mut BTreeSet<EntityUri>,
    over_shown: &BTreeMap<EntityUri, Value>,
    gone: impl IntoIterator<Item = &'a EntityUri>,
    writes: &[BlockWrite],
) {
    let gone = gone.into_iter().filter(|id| over_shown.contains_key(*id));
    deleted.extend(gone.cloned());
    for write in writes {
        if let BlockWrite::SetField { block, .. } = write {
            deleted.remove(block);
        }
    }
}

/// The entry of [`Case::over_shown`] for a line after this act of Holon. `old`:
/// the entry before it, `value`: the shown value in the store after it. An act
/// that sets the value again takes the old one away, and nobody needs a copy
/// of that one.
fn value_over_file(
    old: Option<Value>,
    op: HolonOp,
    value: Option<Value>,
    file_set: bool,
) -> Option<Value> {
    let sets = matches!(
        op,
        HolonOp::SetShown | HolonOp::ClearShown | HolonOp::SetPart | HolonOp::SetUnseen
    ) || op == HolonOp::SetTask && !is_org();
    value
        .filter(|v| shown_in_part(v) && op != HolonOp::SetHidden && file_set)
        .or(old.filter(|_| !sets))
}

impl Case<'_> {
    /// Holon edits lines: the ones of an older store come back with the edit.
    pub fn older_edited(&mut self, old: &Rows, new: &Rows) {
        older_edited(&mut self.older_only, old, new);
        older_edited(&mut self.older_extra, old, new);
    }
}

type Older = BTreeMap<EntityUri, (String, Option<String>)>;

fn older_edited(older: &mut Older, old: &Rows, new: &Rows) {
    let values = new.values();
    for id in new.other_than(old) {
        if let Some(value) = older.get_mut(id) {
            *value = values[id].clone();
        }
    }
}

/// A line of an older store that an act of Holon deletes does not come back.
fn older_deleted<T>(older: &mut BTreeMap<EntityUri, T>, old: &Rows, new: &Rows) {
    for id in old.gone_in(new) {
        older.remove(id);
    }
}

#[test]
fn a_line_of_an_older_store_leaves_the_list_only_when_holon_deletes_it() {
    let rows = |lines: &str| {
        Rows::of_text(&format!("#+ID: p1\n#+TITLE: page\n{lines}"), &page_id()).unwrap()
    };
    let ids = |older: &BTreeMap<EntityUri, ()>| {
        older
            .keys()
            .map(|id| id.id().to_string())
            .collect::<Vec<_>>()
    };
    let (l1, l2, l3) = (
        EntityUri::block("l1"),
        EntityUri::block("l2"),
        EntityUri::block("l3"),
    );
    // l3: Holon deleted it before the start.
    let mut older = BTreeMap::from([(l1.clone(), ()), (l2.clone(), ()), (l3.clone(), ())]);
    let both = rows("- w1 <<l1>>\n- w2 <<l2>>\n");
    let l1_only = rows("- w1 <<l1>>\n");
    older_deleted(&mut older, &both, &l1_only);
    assert_eq!(ids(&older), ["l1", "l3"], "only the deleted line leaves");
    older_deleted(&mut older, &l1_only, &both);
    assert_eq!(
        ids(&older),
        ["l1", "l3"],
        "a line that comes back is not added"
    );
    older_deleted(&mut older, &l1_only, &rows("- w5 <<l1>>\n"));
    assert_eq!(ids(&older), ["l1", "l3"], "an edit deletes nothing");
    older_deleted(&mut older, &l1_only, &rows(""));
    assert_eq!(ids(&older), ["l3"]);
}

/// Only the line of an older store that Holon edits takes the new value.
#[test]
fn a_line_of_an_older_store_takes_only_the_edit_of_holon() {
    let rows = |lines: &str| {
        Rows::of_text(&format!("#+ID: p1\n#+TITLE: page\n{lines}"), &page_id()).unwrap()
    };
    let value = |text: &str| (text.to_string(), None);
    let (l1, l2) = (EntityUri::block("l1"), EntityUri::block("l2"));
    let mut older = BTreeMap::from([(l1.clone(), value("w1")), (l2.clone(), value("w2"))]);
    let old = rows("- w1 <<l1>>\n- w2 <<l2>>\n- w3 <<l3>>\n");
    let new = rows("- w5 <<l1>>\n- w2 <<l2>>\n- w6 <<l3>>\n");
    older_edited(&mut older, &old, &new);
    let want = BTreeMap::from([(l1, value("w5")), (l2, value("w2"))]);
    assert_eq!(older, want, "l2 keeps its value, l3 is no line of it");
}

#[test]
fn a_value_of_holon_over_the_file_goes_only_when_holon_sets_it_again() {
    let old = || Some(Value::Integer(7));
    let text = |v: &str| Some(Value::String(v.into()));
    for (op, value) in [
        (HolonOp::SetShown, text("w5")),
        (HolonOp::SetTask, text("!w5")),
        (HolonOp::SetPart, text("w5~more")),
        (HolonOp::SetUnseen, Some(Value::Integer(8))),
    ] {
        assert_eq!(
            value_over_file(old(), op, value.clone(), false),
            None,
            "{op:?}"
        );
        let part = value.clone().filter(shown_in_part);
        assert_eq!(value_over_file(old(), op, value, true), part, "{op:?}");
    }
    // The file went over the value, and these acts leave it alone.
    for op in [
        HolonOp::Edit,
        HolonOp::EditBold,
        HolonOp::EditBad,
        HolonOp::FirstText,
        HolonOp::BoldWord,
        HolonOp::SetHidden,
    ] {
        for file_set in [false, true] {
            assert_eq!(
                value_over_file(old(), op, text("w5"), file_set),
                old(),
                "{op:?}"
            );
        }
    }
}

#[test]
fn a_line_counts_as_deleted_with_its_value_until_holon_sets_the_value_again() {
    let [l1, l2] = ["l1", "l2"].map(EntityUri::block);
    let over = BTreeMap::from([(l2.clone(), Value::String("w6~more".into()))]);
    let delete = [BlockWrite::Delete(l1.clone())];
    let both = [l1.clone(), l2.clone()];
    let mut deleted = BTreeSet::new();
    deleted_over(&mut deleted, &BTreeMap::new(), &both, &delete);
    assert!(deleted.is_empty(), "no value of Holon over the file");
    deleted_over(&mut deleted, &over, [&l1], &delete);
    assert!(deleted.is_empty(), "the line with the value stays");
    deleted_over(&mut deleted, &over, &both, &delete);
    assert_eq!(
        deleted,
        BTreeSet::from([l2.clone()]),
        "it goes with the line above it"
    );
    let again = [BlockWrite::SetField {
        block: l2,
        field: holon_api::BlockWriteField::parse(SHOWN).unwrap(),
        value: Some(Value::String("w8".into())),
    }];
    deleted_over(&mut deleted, &over, [], &again);
    assert!(
        deleted.is_empty(),
        "a value set after the return is a new one"
    );
}

pub const BACK_BY_HOLON: &str = "Holon brings a line back whose deletion a take-in did not know";

pub const ONLY_TAKES_OUT: &str =
    "Holon only deletes a line after a person deleted the file, so the page goes with the file";

/// The texts of the lines of `page` that `base` has with another text.
pub fn in_another_form(base: &Rows, page: &Rows) -> BTreeSet<String> {
    let other = page
        .ids()
        .filter(|id| base.has(id) && base.text_of(id) != page.text_of(id));
    other.map(|id| page.text_of(id).to_string()).collect()
}
