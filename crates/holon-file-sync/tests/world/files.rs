//! A vault with several page files: the driver of the real core, the steps of
//! the persons and of the machine. The judge is in [`judge`].
//!
//! LEFT OUT: a program that saves a text that it read before another change of
//! the file; damaged and refused texts; a disk that cannot exchange names.

mod blocks;
mod cases;
mod check;
mod cut_later;
mod draw;
pub mod fields;
mod judge;
mod judged;
mod ledger;
mod names;
mod slots;
mod together;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::Effect;
use holon_file_sync::Event;
use holon_file_sync::FileSync;
use holon_file_sync::Now;
use holon_file_sync::Ports;
use holon_file_sync::carry_out;
use holon_file_sync::decide::Job;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::ListedKind;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::net::EffectId;
use holon_file_sync::net::Work;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Hidden;
use holon_file_sync::record::RecordChange;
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
use holon_file_sync::types::WallTime;
use judge::Broken;
use judge::Excused;
use judge::Seen;
use judge::VaultFile;
use judge::judge;
use ledger::Ledger;
use ledger::Line;
use ledger::Side;
use ledger::View;
use ledger::copy_key;
use ledger::new_key;

use super::calls::Call;
use super::calls::Hub;
use super::calls::Kind;
use super::calls::Reply;
use super::calls::SimPorts;
use super::disk::Fault;
use super::disk::SimDisk;
use super::disk::Stage;
use super::editors::HolonOp;
use super::editors::holon_writes;
use super::editors::page_lines;
use super::editors::with_more;
use super::format::IMAGE;
use super::format::Outline;
use super::format::OutlineLine;
use super::format::SHOWN;
use super::format::SOURCE;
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
use super::org::org_block;
use super::org::split_keyword;
use super::org::write_org_over;
use super::property::format;
use super::records::SimRecords;
use super::store::SimStore;
use super::store::StoreState;
use super::store::Told;

const HIDDEN_LOST: &str = "only the lost store had the hidden value";
/// COUNT: row 22 without an id in the file.
pub const NO_ID_DELETED_AND_MOVED: &str = "a person moves a line without an id that Holon deleted";
const HIDDEN_LOST_WITH_RECORDS: &str = "only the lost records had the hidden value";
/// In an order: the last of the things that wait.
const LAST: usize = 99;
const STEP_GUARD: usize = 3_000;
/// Counts the store calls after which a page stands below no deleted line.
const LEFT: &str = "a page left a deleted line";
/// The slow listing comes each 300 s.
const REST: Duration = Duration::from_secs(400);
/// The cut took a word of Holon that the pasted text lacks.
pub const OLDER_AFTER_A_STOP: &str =
    "a stop lost the word, and an older text came before Holon read it again";
pub const PASTED_OLDER: &str = "a carried line came in with an older text";
/// A take-in that ran beside the removal saves the row of the slot again.
const SLOT_AGAIN: &str = "the row of a removed slot is saved again";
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
    /// The last file that a person took away stands at its path again, as it
    /// was.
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
    /// A program that still has the file open that came off a page last saves
    /// it without line `at`.
    SaveLate(usize),
    /// Holon hears nothing of what was done to the files until now.
    Lose,
    /// So many calls and events, in the order of the case.
    Go(usize),
    Wait(u64),
    /// The next call does its work, and its end never comes.
    Hang,
    /// The end of the change that hung comes: a good one, or an error.
    HangEnds(bool),
    /// Time passes until Holon removes a slot. This call does nothing until
    /// [`Step::RemovalEnds`].
    HoldRemoval,
    /// The held removal does its work, and its end comes.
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
    Copy,
}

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
    /// The change that hangs, and its good end.
    hung_change: Option<(u64, Reply)>,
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
    ledger: Ledger,
    /// The parent that a person of Holon gave a page, and all above it.
    under: BTreeMap<EntityUri, Vec<EntityUri>>,
    excused: Excused,
    /// The title of a page after a crash took its new one away.
    names_lost: BTreeMap<String, String>,
    /// The text that Holon last read or wrote at each path.
    known: BTreeMap<String, String>,
    known_of_page: BTreeMap<String, String>,
    /// The lines of each page when the user deleted it in Holon.
    deleted: BTreeMap<String, Vec<Line>>,
    /// The kept copies of a file that Holon wrote over for a page that lived.
    off_a_live_page: BTreeSet<String>,
    /// The conflict files that a listing of this process showed.
    listed_conflicts: BTreeSet<String>,
    /// The take-ins that run and began after a person put their file back.
    take_ins: BTreeMap<EffectId, FileKey>,
    /// The page files that a person took away, with their texts.
    lost: Vec<(String, String)>,
    /// The files of the branch that [`Step::Switch`] brings.
    other_branch: BTreeMap<String, String>,
    /// The paths of `lost` where a copy of a page file stood last.
    lost_copies: BTreeSet<String>,
    /// The last texts of the page files at the paths that they left: by a
    /// deletion, or by a rename over their own copy.
    left_paths: Vec<(String, String)>,
    /// The copies that this process read, each with its page.
    read_copies: BTreeMap<String, String>,
    /// Those of them whose job ended after a read of the file of the page.
    refused_copies: BTreeMap<String, String>,
    /// The take-ins that run.
    looks: BTreeMap<EffectId, String>,
    /// The new texts that can be the file of the page or a new page.
    either: BTreeMap<String, LostId>,
    /// The paths where Holon last read that no file is there.
    gone_seen: BTreeSet<String>,
    /// The pages that a job of Holon took out of the store, also when they
    /// live again.
    let_go: BTreeSet<String>,
    left_a_line: BTreeSet<String>,
    /// The notices that stand, and those that came without a reason.
    stands: Vec<Notice>,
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
            twice: BTreeMap::new(),
            held: None,
            hung_change: None,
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
            ledger: Ledger::default(),
            under: BTreeMap::new(),
            excused: Excused::new(),
            names_lost: BTreeMap::new(),
            known: BTreeMap::new(),
            known_of_page: BTreeMap::new(),
            deleted: BTreeMap::new(),
            off_a_live_page: BTreeSet::new(),
            listed_conflicts: BTreeSet::new(),
            take_ins: BTreeMap::new(),
            other_branch: BTreeMap::new(),
            lost: Vec::new(),
            lost_copies: BTreeSet::new(),
            left_paths: Vec::new(),
            read_copies: BTreeMap::new(),
            refused_copies: BTreeMap::new(),
            looks: BTreeMap::new(),
            either: BTreeMap::new(),
            gone_seen: BTreeSet::new(),
            let_go: BTreeSet::new(),
            left_a_line: BTreeSet::new(),
            stands: Vec::new(),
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
        self.ledger.older_records = true;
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

    fn crash(&mut self, older: usize) {
        let mem = self.store_view();
        self.running.clear();
        self.held = None;
        self.hung_change = None;
        assert!(self.hub.is_empty(), "a port call outlived its future");
        self.disk.removals_stop();
        // The stop came between the two steps of a rename.
        let before = self.files_view();
        for to in std::mem::take(&mut self.twice).into_values() {
            self.ledger.copies.insert(to.clone());
            self.ledger.were_copies.insert(to);
        }
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.core = None;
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
        self.ledger.hung_slots.clear();
        self.ledger.failed.clear();
        self.ledger.hung_listing = false;
        self.take_ins.clear();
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
        self.store.go_back(older);
        self.copies_of_pages_that_are_back();
        let [words, deletions, in_files] =
            (self.ledger).crash(&mem, &view_of(&self.store.saved), &self.files_view());
        *self
            .excused
            .entry("only the lost store had it")
            .or_default() += words;
        let states = self.store.older.iter().chain([&self.store.saved]);
        let had = states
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
        if let Some(page) = page_in(text)
            && self.ledger.copies.contains(name)
        {
            self.read_copies.insert(name.into(), page);
        }
    }

    /// The take-in of a copy refused it when the last reads found its page in
    /// both files.
    fn take_in_ended(&mut self, name: &str) {
        let Some(page) = self.read_copies.get(name) else {
            return;
        };
        let has_it = |text: &String| page_in(text).as_ref() == Some(page);
        let in_copy = self.known.get(name).is_some_and(has_it);
        if in_copy && (self.known.iter()).any(|(file, text)| file != name && has_it(text)) {
            self.refused_copies.insert(name.into(), page.clone());
        }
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
                if judge::told_beside_a_file_that_came_off(&notice, &seen, &ledger) {
                    *(self.excused)
                        .entry("a notice about a page whose file Holon wrote over, with a copy")
                        .or_default() += 1;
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
                if judge::told_before_the_event(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::BEFORE_THE_EVENT)).or_default() += 1;
                }
                if judge::beside_the_written_file(&notice, &seen, &ledger) {
                    *(self.excused.entry(judge::BESIDE_THE_WRITTEN_FILE)).or_default() += 1;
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
                let goes_again = (judge::can_come_for_a_time(&notice, &ledger)
                    && (!matches!(notice.what, What::NoFile(WhyNoFile::Going { .. }))
                        || judge::something_holds_pages(&seen, &ledger)))
                    || judge::is_copy_of_older_records(&notice, &seen, &ledger)
                    || judge::is_slot_of_lost_records(&notice, &seen)
                    || judge::named_at_a_start(&notice, &ledger);
                if !goes_again && !judge::has_a_reason(&notice, &seen, &ledger) {
                    self.without_reason
                        .push((judge::CAME, format!("came without a reason: {notice:?}")));
                } else if !judge::read_both(&notice, &seen, &ledger) {
                    self.without_reason.push((
                        judge::CAME,
                        format!("came before both were read: {notice:?}"),
                    ));
                }
            }
        }
        self.stands = now;
    }

    fn spawn(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            if let Work::Job(job) = &effect.work {
                self.jobs.push((self.now.awake, format!("{job:?}")));
                let mut line = format!("  -> {job:?}");
                line.truncate(line.floor_char_boundary(120));
                self.trace.push(line);
                self.starts_with_news(job);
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
            match future.as_mut().poll(&mut cx) {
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
        if let Call::RemoveSlot(slot, decided) = &call
            && self.disk.slot_goes(slot, decided)
        {
            self.hub.put_back(id, call);
            return;
        }
        let mut changes = match &call {
            Call::Change(change, _) => vec![change.path().clone()],
            _ => Vec::new(),
        };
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
        if let Call::Read(file) = &call
            && hangs
        {
            self.ledger.hung_reads.insert(file.as_str().into());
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
        let reply = match call.kind() {
            Kind::View | Kind::Apply | Kind::ApplyDecided | Kind::Save => {
                let before = self.store.mem.clone();
                let reply = self.store.answer(call, fault);
                let now = &self.store.mem;
                let left = |page: &EntityUri| {
                    let line = &before.blocks[page].parent_id;
                    now.is_live(page) && *line != root() && !now.is_live(line)
                };
                let left: Vec<_> = before.pages().into_iter().filter(left).collect();
                if !left.is_empty() {
                    *self.done.entry(LEFT.into()).or_default() += 1;
                }
                let gone = before.pages().into_iter().filter(|p| !now.is_live(p));
                self.let_go.extend(gone.map(|page| page.id().to_string()));
                (self.left_a_line).extend(left.iter().map(|page| page.id().to_string()));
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
                _ => self.disk.answer(&call, fault),
            },
        };
        if fault != Fault::None {
            let reason = match &reply {
                Reply::SaveRecords(Err(error)) => error.0.0.clone(),
                Reply::Apply(Err(end)) | Reply::ApplyDecided(Err(end)) => end.0.clone(),
                _ => panic!("no rule judges the notice of a failed {kind:?}"),
            };
            self.ledger.failed.push((saved, reason));
        }
        if let Reply::List(Ok(listing)) = &reply {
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
            self.file_came_off(at, changed, &off.text);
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
        let how = match &call_shown {
            Some(change) => format!("    {change} "),
            None => "    ".into(),
        };
        let ended = match &reply {
            Reply::Read(seen) => Some(format!("{how}ended {seen:?}")),
            Reply::Change(end) => Some(format!("{how}ended {end:?}")),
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
        match &reply {
            Reply::Read(DiskSeen::Text(shown))
            | Reply::Change(FileEnd::Changed {
                now: Some(DiskSeen::Text(shown)),
                ..
            }) => {
                let text = shown.text.to_string();
                if let Some(page) = read_outline(&text).ok().and_then(|outline| outline.page) {
                    self.known_of_page.insert(page, text.clone());
                }
                self.known.insert(of, text);
            }
            Reply::Read(DiskSeen::Gone(_)) => _ = self.known.remove(&of),
            _ => {}
        }
        match &reply {
            Reply::Change(FileEnd::Changed { .. }) if moves => {
                *self.done.entry("Holon renamed a file".into()).or_default() += 1;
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
        } else if let Reply::Change(_) = &reply {
            self.hung_change = Some((id, reply));
        }
        self.spawn(Vec::new());
    }

    fn file_came_off(&mut self, name: &str, expected: &str, off: &str) {
        let page = |text: &str| Some(read_outline(text).ok()?.page);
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
        self.ledger.store_has(|| view_of(&self.store.mem));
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
        let is_due = due.is_some_and(|due| due <= to);
        if is_due {
            self.tell(Event::Due);
        }
        is_due
    }

    fn pass(&mut self, time: Duration) {
        let limit = self.now.awake + time;
        for _ in 0..STEP_GUARD {
            if !self.go(false) && !self.go_on(limit) {
                return;
            }
        }
        panic!("more than {STEP_GUARD} steps in {time:?}");
    }

    fn store_view(&self) -> View {
        view_of(&self.store.mem)
    }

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

    fn open(&mut self) -> Option<()> {
        let mut inside = self.page_files();
        inside.retain(|name| self.disk.is_closed(name));
        self.disk.closed.clear();
        self.all_can_read(inside)
    }

    /// The page that the file names, or that Holon made of it.
    fn page_at(&self, name: &str) -> Option<String> {
        let named = self.outline(name)?.page;
        named.or_else(|| self.ledger.adopted.get(name).cloned())
    }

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
        self.disk.write_in_place(name, &text);
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.touched.push(path(name));
    }

    /// A line that the text lacks is no deletion (contract, W3): it stays
    /// wanted, and only the notice about it has a reason.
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
                self.ledger.line_was_cut(id, &page);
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
        let lines = &mut outline.lines;
        let at = if lines.is_empty() {
            0
        } else {
            at % lines.len()
        };
        if lines.is_empty() && op != Op::Add {
            return None;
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
        }
        self.save(name, &outline);
        Some(())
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

    /// Returns the lines that the file loses, as it had them.
    fn cut(&mut self, name: &str, carried: &[OutlineLine]) -> Vec<Line> {
        let Some(mut outline) = self.outline(name) else {
            return Vec::new();
        };
        let before = view_lines(&outline.lines);
        take_out(&mut outline, carried);
        let after = view_lines(&outline.lines);
        self.save(name, &outline);
        let gone = |line: &Line| line.id.is_some() && after.iter().all(|l| l.id != line.id);
        before.into_iter().filter(gone).collect()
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
            CarryWhat::CutWithAllBelow => below(&from, at).end,
        };
        let carried = &from[at..end];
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
        let has_field = carried.iter().any(fields::line_has_field);
        self.met([(fields::FIELDS_CARRIED, !one_file && has_field)]);
        if !cuts {
            self.ledger.second_made(&view_lines(carried));
        }
        if one_file && carry.paste_first {
            let mut outline = self.outline(from_name)?;
            take_out(&mut outline, carried);
            put_in(&mut outline, behind, carried);
            self.save(from_name, &outline);
        } else {
            let mut off = Vec::new();
            if cuts && !carry.paste_first {
                off = self.cut(from_name, carried);
                between(self);
            }
            // Holon can have taken the file away.
            self.disk.text(to_name)?;
            self.paste(to_name, behind, carried);
            if cuts && carry.paste_first {
                between(self);
                off = self.cut(from_name, carried);
            }
            let now = self.files_view();
            if !one_file {
                let [older, lost] = self.ledger.moved_with_old_texts(&off, &now);
                *self.done.entry(PASTED_OLDER.into()).or_default() += u64::from(older > 0);
                *self.excused.entry(OLDER_AFTER_A_STOP).or_default() += lost;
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
        }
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
            self.ledger.has_a_page(&name, &page, &twins);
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
            let old = notices.iter().find_map(refused_for_it);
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
            .filter(|_| page.is_none());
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
        (live && !self.page_files().iter().any(has_page)).then_some(page)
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
            let what = "Holon wrote a page over the file that a person exchanged with its own";
            *self.done.entry(what.into()).or_default() += 1;
        }
        let was_copy = self.ledger.stands_again(page, name, renamed);
        if was_copy {
            return;
        }
        match self.copy_of(other) {
            Some(copy) if self.store.mem.is_live(&EntityUri::block(other)) => {
                self.ledger.only_the_copy_is_left(other, &copy);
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
        let title = self.title(other).expect("the page is in the store");
        self.ledger
            .can_be_called(other, [ledger::file_name(&title).to_string()]);
        self.ledger.gone_paths.extend(was_at);
        let put_at = (judge::stem(name).to_string(), true);
        self.ledger.put_at.insert(other.into(), put_at);
        let what = "Holon took the file of a page off the path of another one";
        *self.done.entry(what.into()).or_default() += 1;
    }

    /// The person takes this file away, by a deletion or with another file.
    fn lose_file(&mut self, name: &str) {
        self.ledger.gone_paths.insert(name.into());
        self.disk.placeholders.remove(name);
        let before = self.files_view();
        if self.ledger.new_files.contains(name) {
            self.disk.remove(name);
            self.ledger.did(Side::Outside, &before, &self.files_view());
            self.ledger.new_files.remove(name);
            self.ledger.unreadable.remove(name);
            self.touched.push(path(name));
            return;
        }
        let page = self.page_at(name).unwrap();
        self.ledger.adopted.remove(name);
        let text = self.disk.text(name).unwrap().to_string();
        self.lost.push((name.into(), text.clone()));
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
                self.ledger.only_the_copy_is_left(&page, &copy);
            }
            copy => {
                self.ledger.did(Side::Outside, &before, &self.files_view());
                self.ledger.copies.remove(name);
                if !was_copy {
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
                    self.ledger.file_went(&page);
                }
                if copy.is_some() {
                    self.copy_decides(&page, name);
                }
            }
        }
        self.touched.push(path(name));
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
        let after = self.files_view();
        self.ledger.taken.remove(&page);
        self.ledger.back.insert(page.clone(), name.into());
        let store = self.store_view();
        // OLDFILEBACK1987, for each line. A page that went lives again with all
        // its lines in a file with another text, and in one that comes after
        // Holon saw that the old one is gone.
        let known = match store.contains_key(&page) {
            true => self.known_of_page.get(&page),
            false => self.known.get(name).filter(|known| *known == text),
        };
        let known = known.map_or(Vec::new(), |known| {
            view_lines(&read_outline(known).unwrap().lines)
        });
        let last = (self.known_of_page.get(&page)).or_else(|| self.known.get(name));
        let last = last.map_or(Vec::new(), |last| {
            view_lines(&read_outline(last).unwrap().lines)
        });
        let away = self.ledger.moved_off(&page, &after, &last);
        let stay_away = self.ledger.put_back(&page, &before, &after, &known);
        *self.excused.entry("BACKBESIDEMOVED1987").or_default() += away.len() as u64;
        self.ledger.stay_moved(&page, away);
        *self.excused.entry("OLDFILEBACK1987").or_default() += stay_away;
        if store.get(&page).is_some_and(|lines| *lines != after[&page]) {
            self.ledger.shows_an_old_text(&page);
        }
        self.touched.push(path(name));
        Some(())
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

    /// The text of the last sync of the page whose file is at this path. The
    /// file can have come from another path that Holon did not look at again.
    fn synced(&self, name: &str, page: &str) -> Option<&String> {
        let names_it = |text: &&String| read_outline(text).unwrap().page.as_deref() == Some(page);
        let at_path = self.known.get(name).filter(names_it);
        planted_faults::fault!(
            "holon-file-sync::the-judge-knows-a-renamed-file-only-at-its-old-path",
            at_path.or_else(|| self.known_of_page.get(page)),
            at_path
        )
    }

    /// The page was deleted in Holon and its file goes: a copy with the text of
    /// the last sync goes, too, and another one brings the page back.
    fn copy_decides(&mut self, page: &str, home: &str) {
        let copy = self.copy_of(page).expect("a copy of the page");
        let goes = self.disk.text(&copy) == self.synced(home, page).map(String::as_str);
        self.ledger.the_copy_decides(page, &copy, goes);
    }

    fn delete_page(&mut self, page: &str) -> Option<()> {
        let id = EntityUri::block(page);
        if !self.store.mem.is_live(&id) {
            return None;
        }
        let lines = self.store_view().remove(page).unwrap_or_default();
        self.holon(&[BlockWrite::Delete(id)])?;
        self.deleted.insert(page.into(), lines);
        self.ledger.deleted_in_holon(page);
        let is_home = |name: &String| {
            !self.ledger.copies.contains(name) && self.page_at(name).as_deref() == Some(page)
        };
        if self.copy_of(page).is_some()
            && let Some(home) = self.page_files().into_iter().find(is_home)
            && self.disk.text(&home) == self.synced(&home, page).map(String::as_str)
        {
            self.copy_decides(page, &home);
        }
        Some(())
    }

    /// All at one moment; no target is there.
    fn rename(&mut self, paths: &[(String, String)]) {
        // Holon cannot know that a file without an id has only another name.
        for (old, _) in paths {
            if self.outline(old).unwrap().page.is_none() {
                self.ledger.gone_paths.insert(old.clone());
            }
        }
        let twins = self.new_twins(paths);
        self.ledger.twins.extend(twins);
        let inodes: Vec<_> = paths
            .iter()
            .map(|(old, _)| self.disk.names.remove(old).unwrap())
            .collect();
        for ((old, new), inode) in paths.iter().zip(inodes) {
            let was = self.disk.names.insert(new.clone(), inode);
            if self.disk.placeholders.remove(old) {
                self.disk.placeholders.insert(new.clone());
            }
            assert!(was.is_none(), "{new} is there");
            self.touched.extend([path(old), path(new)]);
        }
        self.ledger.renamed(paths);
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
        for (old, new) in paths {
            if judge::stem(old) != judge::stem(new) && !self.ledger.copies.contains(new) {
                if let Some(page) = self.page_at(new) {
                    self.names_lost.remove(&page);
                    self.ledger.named(&page, Side::Outside, judge::stem(new));
                }
            }
        }
    }

    /// The copies that Holon can take for the file of the page after this
    /// rename: it never read the copy, or the copy gets the path of the file.
    fn new_twins(&self, paths: &[(String, String)]) -> Vec<String> {
        let new = |old: &String| paths.iter().find(|(path, _)| path == old).map(|(_, n)| n);
        let files = self.page_files();
        let is_twin = |copy: &&String| {
            let same = |f: &&String| {
                !self.ledger.copies.contains(*f) && self.disk.text(f) == self.disk.text(copy)
            };
            let home = files.iter().find(same);
            home.is_some_and(|home| {
                (new(home).is_some() && !self.known.contains_key(*copy)) || new(copy) == Some(home)
            })
        };
        self.ledger.copies.iter().filter(is_twin).cloned().collect()
    }

    /// `None`: a page below a line forbids it, and nothing changed.
    fn holon(&mut self, writes: &[BlockWrite]) -> Option<()> {
        let before = self.store_view();
        match self.store.change(&[], writes) {
            Applied::Done(_) => {}
            Applied::Never(StoreRefusal::PageBelow { .. } | StoreRefusal::Cycle(_)) => return None,
            end => panic!("{writes:?} ends {end:?}"),
        }
        self.ledger.did(Side::Holon, &before, &self.store_view());
        self.told.append(&mut self.store.told);
        Some(())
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
        Some(())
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
        let word = match op {
            Op::Delete | Op::CutWords => String::new(),
            _ => self.ledger.new_word(),
        };
        let lines = self.store.mem.subtree(&page).split_off(1);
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
        };
        let writes = holon_writes(&self.store, &page, op, at, 0, &word)?;
        self.holon(&writes)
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
        let mut targets = lines(&to);
        targets.retain(|t| moves.iter().all(|m| m.block.id != t.block.id));
        if !self.store.mem.is_live(&to) {
            return None;
        }
        let place = match targets.get(to_at % targets.len().max(1)) {
            Some(target) => Place {
                parent: target.place.parent.clone(),
                after: Some(target.block.id.clone()),
            },
            None => Place {
                parent: to.clone(),
                after: None,
            },
        };
        if self.store.mem.place_of(&line) == place {
            return None;
        }
        self.holon(&[BlockWrite::Move { block: line, place }])?;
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
        self.adopt();
        self.trace
            .push(format!("{:?} STEP {step:?}", self.now.awake));
        let (first, second) = match step {
            Step::Edit(a, ..)
            | Step::PutBlock(a, ..)
            | Step::ShiftIn(a, _)
            | Step::DeleteFile(a)
            | Step::NewFile(a, _)
            | Step::OldText(a)
            | Step::Readable(a, _)
            | Step::Conflict(a, _)
            | Step::Placeholder(a, _) => (a, ""),
            Step::Rename(a, b) | Step::Exchange(a, b) | Step::CopyFile(a, b) => (a, b),
            Step::Carry(carry) => (carry.from, carry.to),
            Step::PasteBlock(paste) => (paste.from, paste.to),
            _ => ("", ""),
        };
        let first = self.name(first, "");
        let second = self.name(second, &first);
        let (first, second) = (first.as_str(), second.as_str());
        if !first.is_empty() {
            self.trace.push(format!("  of {first} {second}"));
        }
        let (page, to_page) = match step {
            Step::Holon(page, ..)
            | Step::HolonBlock(page, ..)
            | Step::DeletePage(page)
            | Step::ShiftHolon(page, _)
            | Step::NewPageBelow(page, ..)
            | Step::Name(page, _)
            | Step::SameWord(page, ..) => (page, ""),
            Step::Move { page, to, .. } | Step::Under(page, to) => (page, to),
            _ => ("", ""),
        };
        let [page, to_page] = [page, to_page].map(|name| self.page_name(name));
        if !page.is_empty() {
            self.trace.push(format!("  of {page} {to_page}"));
        }
        let there = |files: &Self, name: &str| files.disk.text(name).is_some();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let did = match step {
            Step::Edit(_, op, at) => self.edit(first, op, at),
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
                        self.lose_file(second);
                    }
                    self.rename(&[pair(first, second)]);
                })
            }
            Step::Exchange(..) => {
                let both = there(self, first) && there(self, second) && first != second;
                both.then(|| self.rename(&[pair(first, second), pair(second, first)]))
            }
            Step::CopyFile(..) => self.copy_file(first, second),
            Step::DeleteFile(_) => there(self, first).then(|| self.lose_file(first)),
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
                (self.ledger.unreadable.remove(first) || slots).then(|| {
                    // The slots alone can be read again.
                    if !first.is_empty() {
                        self.touched.push(path(first));
                    }
                })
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
            Step::BringBack => self
                .lost
                .last()
                .cloned()
                .and_then(|(name, text)| self.bring_back(&name, &text)),
            Step::Checkout(come) => self.checkout(come),
            Step::Holon(_, op, at) => self.holon_edit(&page, op, at),
            Step::Move { at, to_at, .. } => self.holon_move(&page, at, &to_page, to_at),
            Step::DeletePage(_) => self.delete_page(&page),
            Step::HangEnds(good) => self.hung_change.take().map(|(id, reply)| {
                let file = self.ledger.hung.pop().expect("this change hangs");
                self.ledger.hung.clear();
                let reply = match good {
                    true => reply,
                    false => {
                        let reason = "the change that hung failed".to_string();
                        self.ledger.failed.push((file, reason.clone()));
                        Reply::Change(FileEnd::NotKnown(Reason(reason)))
                    }
                };
                self.hub.end(id, reply);
                self.spawn(Vec::new());
            }),
            Step::HoldRemoval => self.hold_removal(),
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
            Step::Name(_, new) => {
                let block = EntityUri::block(&page);
                let is = |title: &String| title == new;
                (self.title(&page).filter(|title| !is(title))).and_then(|_| {
                    self.holon(&[BlockWrite::SetField {
                        block,
                        field: BlockWriteField::Content,
                        value: Some(Value::String(new.into())),
                    }])?;
                    self.names_lost.remove(&page);
                    let taken_in = (self.records.disk.files.iter())
                        .find(|r| r.page.id() == page && r.base_file.is_none())
                        .map(|r| judge::stem(r.file.as_str()).to_string());
                    if taken_in.is_some_and(|stem| self.ledger.name_was_taken_in(&page, &stem)) {
                        *(self.excused.entry(judge::NEWER_TITLE)).or_default() += 1;
                    }
                    self.ledger.named(&page, Side::Holon, new);
                    Some(())
                })
            }
            Step::Called(page, name) => Some(self.is_called(page, name)),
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
        };
        self.stand_in();
        let name = format!("{step:?}");
        let name = name.split(['(', ' ']).next().unwrap();
        let did = if did.is_some() { "" } else { " did nothing" };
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
            assert_eq!(title, name, "{page}\n{trace}");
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
        let before = self.files_view();
        let text = self.disk.text(from).unwrap().to_string();
        self.disk.create(to, &text);
        self.ledger.copies.insert(to.into());
        // A program that saves by a rename and a new file does the same, so the
        // path decides. Nobody can tell the two apart when Holon read the page
        // only at a third path.
        let read_at = |path: &str| {
            let text = self.known.get(path);
            text.is_some_and(|text| read_outline(text).unwrap().page == page)
        };
        let read_before = (page.as_ref()).is_some_and(|page| self.known_of_page.contains_key(page));
        if read_at(to) || read_before && !read_at(from) {
            self.ledger.twins.insert(to.into());
        }
        self.ledger.were_copies.insert(to.into());
        self.ledger.did(Side::Outside, &before, &self.files_view());
        self.touched.push(path(to));
        Some(())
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
            untold: (self.touched.iter())
                .map(|file| file.as_str().to_string())
                .collect(),
            known_of_page: self.known_of_page.clone(),
            conflicts,
            never_listed,
            placeholders: self.disk.placeholders.clone(),
            closed: self.disk.closed.clone(),
            let_go: self.let_go.clone(),
            unwanted: (self.off_a_live_page.iter())
                .filter(|text| self.is_unwanted(text))
                .cloned()
                .collect(),
            going: (self.records.disk.no_file.iter())
                .filter(|row| matches!(row.why, WhyNoFile::Going { .. }))
                .map(|row| row.page.id().to_string())
                .collect(),
            slots: (self.disk.slots().iter())
                .filter_map(|slot| Some(self.disk.text(&slot.0)?.to_string()))
                .collect(),
            left_a_line: self.left_a_line.clone(),
            ..Seen::default()
        };
        seen.find_cuts(&self.ledger);
        for page in self.store.mem.pages() {
            let block = &self.store.mem.blocks[&page];
            seen.titles
                .insert(page.id().into(), [block.title(), shown_title(block)]);
        }
        seen.hidden = hidden_of(&self.store.mem).collect();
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
        self.pages_in_unread_slots_went();
        self.ledger.failed.clear();
        self.ledger.at_rest();
        let seen = self.seen();
        let double = self.ledger.stays_double(&seen.store);
        if double > 0 {
            *(self.excused)
                .entry("a line that a person cut while Holon wrote its file stays (CUTINSLOT1987)")
                .or_default() += double;
        }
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
        broken.extend(judge(&seen, &self.ledger, &mut self.excused));
        broken.extend(self.empty_pages_rest(&seen));
        let there = self.disk.slots();
        let rows = self.records.disk.slots.iter().map(|row| &row.name);
        for slot in rows.filter(|name| !there.contains(name)) {
            broken.push((
                judge::SLOT_ROW,
                format!("{slot:?} is empty, and its row stays"),
            ));
        }
        // Too many jobs have this reason only beside its notice.
        let tried_again = (broken.iter())
            .any(|red| check::waits_for(red) == Some(check::UNREADABLE_PATH))
            .then_some(check::UNREADABLE_PATH);
        let jobs = |red: &(u8, String)| tried_again.filter(|_| red.0 == 9);
        broken.retain(|red| match check::waits_for(red).or_else(|| jobs(red)) {
            Some(what) => {
                self.waits.entry(what).or_insert(red.1.clone());
                false
            }
            None => true,
        });
        if broken.is_empty() {
            let hangs = |file: &String| judge::told_hanging(file, &seen, &self.ledger);
            if !seen.files.keys().any(hangs) {
                judge::keep_copies_of_older_records(&seen, &mut self.ledger);
                self.ledger.accept(&seen.store);
            }
            self.ledger.names_now(&seen);
            self.ledger.hidden_now(&seen);
            return Ok(seen);
        }
        Err(broken)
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
