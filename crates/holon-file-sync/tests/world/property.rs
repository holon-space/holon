//! The property of the core on one page and one file: whatever both sides
//! type, no word is lost in silence, and at rest both sides agree.

use std::any::Any;
use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use holon_api::EntityUri;
use holon_api::Value;
use holon_api::block::Block;
use holon_file_sync::Ports;
use holon_file_sync::format::Format;
use holon_file_sync::notice::Notice;
use holon_file_sync::record::Base;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Owed;
use holon_file_sync::record::TakenText;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::calls::Hub;
use super::calls::Kind;
use super::calls::SimPorts;
use super::case::Action;
use super::case::BUFFERS;
use super::case::Case;
use super::case::FILE;
use super::case::Odd;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::Fault;
use super::disk::SimDisk;
use super::driver::Counts;
use super::driver::STEPS_AT_PANIC;
use super::driver::World;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::examples::fault_of;
use super::fault_cases::back_without_a_list;
use super::fault_cases::file_at_a_free_path;
use super::fault_cases::first_slot_saved_last;
use super::format::CharMerge;
use super::format::Outline;
use super::format::OutlineFormat;
use super::format::OutlineLine;
use super::format::is_org;
use super::format::root;
use super::format::use_org;
use super::format::write_outline;
use super::last_save::LastSaves;
use super::oracle::Ledger;
use super::oracle::Side;
use super::oracle::Why;
use super::oracle::hidden_values;
use super::org::OrgFormat;
use super::places;
use super::places::TOS;
use super::places::To;
use super::quality;
use super::quality::Found;
use super::records::MOST_LOST;
use super::sides::Rows;
use super::sides::Sides;
use super::store::SimStore;

static OUTLINE: OutlineFormat = OutlineFormat;
static ORG: OrgFormat = OrgFormat;

pub fn format() -> &'static dyn Format {
    if is_org() { &ORG } else { &OUTLINE }
}
static MERGE: CharMerge = CharMerge;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    FileOnly,
    PageOnly,
    Both,
    /// The first start after the update: the file is the render of the store,
    /// and its record is one of the version before.
    Upgraded,
    /// Both sides, and the saved notes are damaged.
    NotesLost,
    /// The file is the render of the store; its record has a base that cannot
    /// be read.
    BaseNotKnown,
    /// The same, and the saved base is a text that is no page.
    BaseNoPage,
    /// Both sides have the same lines, the last one has no id in the file, and
    /// there is no record.
    Idless,
    /// The same, and the record has a base that cannot be read.
    IdlessNoBase,
}

/// What the notices of a static example must show at some rest.
#[derive(Clone, Copy)]
pub enum Want {
    Nothing,
    Has(&'static str, fn(&Notice) -> bool),
    Lacks(&'static str, fn(&Notice) -> bool),
    /// Shown at some rest, and gone at the last one.
    Ends(&'static str, fn(&Notice) -> bool),
    /// Shown at the last rest.
    Stays(&'static str, fn(&Notice) -> bool),
    /// The one notice at the last rest.
    Only(&'static str, fn(&Notice) -> bool),
}

fn fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        12 => Just(Fault::None),
        2 => Just(Fault::Before),
        2 => Just(Fault::After),
        1 => Just(Fault::Never),
        1 => Just(Fault::Hang),
        1 => Just(Fault::Late),
    ]
}

fn real_fault() -> impl Strategy<Value = Fault> {
    prop_oneof![
        2 => Just(Fault::Before),
        2 => Just(Fault::After),
        1 => Just(Fault::Never),
        1 => Just(Fault::Hang),
        1 => Just(Fault::Late),
    ]
}

fn kind() -> impl Strategy<Value = Kind> {
    use Kind::*;
    prop::sample::select(vec![
        Read,
        List,
        Change,
        FreeSlot,
        LookAtSlot,
        ReadSlot,
        RemoveSlot,
        Keep,
        View,
        Apply,
        ApplyDecided,
        Save,
        SaveRecords,
        Follow,
    ])
}

fn action() -> impl Strategy<Value = Action> {
    let holon_op = prop_oneof![
        3 => Just(HolonOp::Edit),
        1 => Just(HolonOp::Prepend),
        1 => Just(HolonOp::Append),
        1 => Just(HolonOp::EditLast),
        1 => Just(HolonOp::CutLast),
        2 => Just(HolonOp::AddAfter),
        1 => Just(HolonOp::AddChild),
        1 => Just(HolonOp::Delete),
        1 => Just(HolonOp::BringBack),
        1 => Just(HolonOp::Move),
        1 => Just(HolonOp::MoveUnder),
        2 => Just(HolonOp::SetShown),
        1 => Just(HolonOp::ClearShown),
        1 => Just(HolonOp::LongText),
        1 => Just(HolonOp::Middle),
        2 => prop::sample::select(TOS.to_vec()).prop_map(|to| HolonOp::MoveBlock { n: 1, to }),
        1 => Just(HolonOp::DeleteBlock(2)),
        1 => (2..=3usize).prop_map(HolonOp::AddBlock),
        1 => Just(HolonOp::SetHidden),
        1 => Just(HolonOp::EditBold),
        1 => Just(HolonOp::BoldWord),
        2 => Just(HolonOp::SetTask),
        1 => Just(HolonOp::SetPart),
        1 => Just(HolonOp::SetUnseen),
        1 => Just(HolonOp::EditBad),
        1 => Just(HolonOp::Title),
        1 => Just(HolonOp::PageShown),
        1 => Just(HolonOp::PageSecond),
        1 => Just(HolonOp::PageTop),
        2 => Just(HolonOp::PagePlain),
    ];
    let text_op = prop_oneof![
        4 => Just(TextOp::Edit),
        3 => Just(TextOp::Add),
        1 => Just(TextOp::AddChild),
        1 => Just(TextOp::Delete),
        1 => Just(TextOp::Unwrap),
        1 => Just(TextOp::MoveUnder),
        2 => prop::sample::select(TOS.to_vec()).prop_map(|to| TextOp::MoveBlock { n: 1, to }),
        1 => Just(TextOp::DeleteBlock(2)),
        1 => (2..=3usize).prop_map(TextOp::AddBlock),
        1 => (1..=2usize).prop_map(TextOp::CutBlock),
        1 => (1..=2usize).prop_map(TextOp::CopyBlock),
        2 => Just(TextOp::InsertCut),
        1 => Just(TextOp::StripId),
        1 => Just(TextOp::Paste),
        1 => Just(TextOp::PasteMore),
        2 => Just(TextOp::Append),
        1 => Just(TextOp::EditLast),
        1 => Just(TextOp::CutLast),
        1 => Just(TextOp::Retype),
        1 => Just(TextOp::Garble),
        1 => Just(TextOp::EditBold),
        3 => Just(TextOp::SetTask),
        1 => Just(TextOp::TypedName),
        1 => Just(TextOp::Title),
        1 => Just(TextOp::PageShown),
        1 => Just(TextOp::PageSecond),
        1 => Just(TextOp::PageTop),
        2 => Just(TextOp::SetShown),
        2 => Just(TextOp::ClearShown),
        1 => Just(TextOp::LongText),
        1 => Just(TextOp::Middle),
    ];
    let how = prop_oneof![
        4 => Just(SaveHow::InPlace),
        2 => Just(SaveHow::Rename),
        1 => Just(SaveHow::DeleteCreate),
        1 => Just(SaveHow::EmptyThenWrite),
    ];
    let back = prop_oneof![6 => Just(0usize), 1 => 1..4usize];
    let buffer = || 0..BUFFERS;
    prop_oneof![
        5 => (holon_op, 0..8usize, 0..8usize)
            .prop_map(|(op, at, other)| Action::Holon { op, at, other }),
        2 => buffer().prop_map(|buffer| Action::Open { buffer }),
        5 => (buffer(), text_op, 0..8usize, 0..8usize)
            .prop_map(|(buffer, op, at, other)| Action::Type { buffer, op, at, other }),
        1 => buffer().prop_map(|buffer| Action::Undo { buffer }),
        3 => (buffer(), how).prop_map(|(buffer, how)| Action::Save { buffer, how }),
        1 => buffer().prop_map(|buffer| Action::Finish { buffer }),
        1 => buffer().prop_map(|buffer| Action::Late { buffer }),
        1 => Just(Action::DeleteFile),
        1 => prop_oneof![Just(Action::DeletePage), Just(Action::PageBack)],
        5 => (0..4usize, prop::bool::weighted(0.1))
            .prop_map(|(at, double)| Action::Deliver { at, double }),
        1 => (0..4usize).prop_map(|at| Action::Lose { at }),
        1 => Just(Action::WatchLost),
        6 => (0..4usize, fault()).prop_map(|(at, fault)| Action::Release { at, fault }),
        2 => (kind(), real_fault()).prop_map(|(kind, fault)| Action::ReleaseKind { kind, fault }),
        1 => (0..4usize).prop_map(|at| Action::EndLate { at }),
        1 => (0..4usize, 0..5usize, prop::bool::weighted(0.3), prop::bool::weighted(0.2))
            .prop_map(|(at, pick, agent, old)| Action::Answer { at, pick, agent, old }),
        1 => (0..4usize).prop_map(|at| Action::Close { at }),
        1 => kind().prop_map(Action::RunUntil),
        1 => (back, 0..=MOST_LOST).prop_map(|(back, commits)| match commits {
            0 => Action::Crash { back },
            commits => Action::CrashOldRecords { commits },
        }),
        1 => Just(Action::FolderGone),
        1 => Just(Action::Stop),
        1 => (0..4usize).prop_map(Action::DamageRows),
        1 => (0..8usize, any::<bool>()).prop_map(|(at, lines_gone)| Action::DamagePage { at, lines_gone }),
        1 => Just(Action::CutSlots),
        1 => Just(Action::Settle),
        1 => prop::sample::select(vec![
            Odd::SecondName,
            Odd::NotStill,
            Odd::PartUnreadable,
            Odd::PageOpen,
        ])
        .prop_map(Action::Odd),
        1 => prop_oneof![Just(10u64), Just(1_100), Just(5_100), Just(600_100)]
            .prop_map(|ms| Action::Advance { ms }),
        1 => prop_oneof![Just(1_000u64), Just(3_600_000)].prop_map(|ms| Action::Sleep { ms }),
        2 => Just(Action::Rest),
    ]
}

fn start() -> impl Strategy<Value = Start> {
    prop_oneof![
        3 => Just(Start::FileOnly),
        3 => Just(Start::PageOnly),
        4 => Just(Start::Both),
        1 => Just(Start::Upgraded),
        1 => Just(Start::NotesLost),
        1 => Just(Start::BaseNotKnown),
        1 => Just(Start::BaseNoPage),
        1 => Just(Start::Idless),
        1 => Just(Start::IdlessNoBase),
    ]
}

/// Before and after the next look or listing.
fn some_time() -> impl Strategy<Value = u64> {
    prop::sample::select(vec![0, 1_000, 6_000, 310_000, 620_000])
}

/// A program and Holon set a keyword on one line, and neither knows of the
/// other.
fn two_keywords(at: usize, typed: usize, set: usize) -> Vec<Action> {
    vec![
        Action::Open { buffer: 0 },
        Action::Type {
            buffer: 0,
            op: TextOp::SetTask,
            at,
            other: typed,
        },
        Action::Holon {
            op: HolonOp::SetTask,
            at,
            other: set,
        },
        Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
    ]
}

/// The mark of the first take-in is saved, the store has a change that the mark
/// does not know, and the app ends before the Apply.
fn mark_without_its_apply(op: HolonOp, at: usize, crash: bool) -> Vec<Action> {
    vec![
        Action::AtOnce,
        Action::Holon { op, at, other: 0 },
        Action::ReleaseKind {
            kind: Kind::SaveRecords,
            fault: Fault::Hang,
        },
        if crash {
            Action::Crash { back: 0 }
        } else {
            Action::Stop
        },
        Action::Rest,
    ]
}

/// A start, and for some cases the steps to a call of a kind that rarely comes
/// up, with its fault.
fn first_steps() -> impl Strategy<Value = (Start, Vec<Action>)> {
    prop_oneof![
        12 => start().prop_map(|start| (start, Vec::new())),
        8 => (prop::sample::select(vec![Start::Both, Start::FileOnly]), grown()),
        4 => (prop::sample::select(FAULT_KINDS.to_vec()), prop::sample::select(FAULTS.to_vec()))
            .prop_map(|(kind, fault)| (Start::Both, fault_of(kind, fault))),
        1 => (any::<bool>(), some_time())
            .prop_map(|(cut, ms)| (Start::PageOnly, file_at_a_free_path(cut, ms))),
        1 => (any::<bool>(), some_time())
            .prop_map(|(no_read, ms)| (Start::Both, back_without_a_list(no_read, ms))),
        1 => (0..3usize, some_time())
            .prop_map(|(at, ms)| (Start::Both, first_slot_saved_last(at, ms))),
        1 => (prop::sample::select(FIRST_WRITE_KINDS.to_vec()), prop::sample::select(FAULTS.to_vec()))
            .prop_map(|(kind, fault)| {
                let refused = Action::ReleaseKind { kind, fault };
                (Start::PageOnly, vec![Action::AtOnce, Action::RunUntil(kind), refused])
            }),
        1 => (0..3usize, 0..9usize, 0..9usize)
            .prop_map(|(at, typed, set)| (Start::Both, two_keywords(at, typed, set))),
        1 => (prop::sample::select(vec![HolonOp::Edit, HolonOp::AddAfter, HolonOp::Delete]), 0..3usize, any::<bool>())
            .prop_map(|(op, at, crash)| (Start::IdlessNoBase, mark_without_its_apply(op, at, crash))),
    ]
}

/// `RANDOM_SEED=<number>` gives the cases of that seed again, `RANDOM_SEED=new`
/// new ones; without it the seeds are fixed.
pub fn random_seed() -> u64 {
    match std::env::var("RANDOM_SEED").as_deref() {
        Err(_) => 1,
        Ok("new") => std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
        Ok(seed) => seed
            .parse()
            .unwrap_or_else(|e| panic!("RANDOM_SEED={seed} is no number: {e}")),
    }
}

/// The static examples and the random runners share these threads.
const THREADS: usize = 4;
/// The random cases run in this many parts.
const RUNNERS: usize = 8;

const FAULTS: [Fault; 5] = [
    Fault::Before,
    Fault::After,
    Fault::Never,
    Fault::Hang,
    Fault::Late,
];

/// The calls of the first write of a page without a file.
const FIRST_WRITE_KINDS: [Kind; 4] = [Kind::View, Kind::FreeSlot, Kind::Change, Kind::SaveRecords];

/// The kinds of call whose every fault must come up in a run.
const FAULT_KINDS: [Kind; 14] = [
    Kind::LookAtSlot,
    Kind::ReadSlot,
    Kind::RemoveSlot,
    Kind::Keep,
    Kind::Follow,
    Kind::Read,
    Kind::List,
    Kind::Change,
    Kind::FreeSlot,
    Kind::View,
    Kind::Apply,
    Kind::ApplyDecided,
    Kind::Save,
    Kind::SaveRecords,
];

static COUNTS: Mutex<Option<Counts>> = Mutex::new(None);

thread_local! {
    // The counts of the last case that ended on this thread.
    static LAST_COUNTS: RefCell<BTreeMap<String, u64>> = const { RefCell::new(BTreeMap::new()) };
}

pub fn last_count(what: &str) -> u64 {
    LAST_COUNTS.with_borrow(|c| c.get(what).copied().unwrap_or(0))
}

/// After a start the core has the base of the record that it read. The second
/// half of an old save writes an old title over the new one: when the record
/// was saved with the new title, the check excuses it once; when its save
/// failed before, the new title stands, without an excuse.
#[test]
fn after_a_start_an_old_save_takes_the_title_only_when_the_record_had_it() {
    use super::case::TAKEN_BY_START_BASE;
    for (records, excused) in [(Fault::After, 1), (Fault::Before, 0)] {
        for org in [false, true] {
            let steps = super::examples::old_title_after_a_stop(records);
            run_checked(org, Start::Both, false, &steps, Want::Nothing, true)
                .unwrap_or_else(|e| panic!("records end {records:?}, org {org}: {e}"));
            let count = last_count(TAKEN_BY_START_BASE);
            assert_eq!(count, excused, "records end {records:?}, org {org}");
        }
    }
}

/// Assures that a whole save of a text that an answer put aside is still
/// judged: its typed word must be in a kept copy.
#[test]
fn a_whole_save_of_a_put_aside_text_is_judged() {
    const KEPT: &str = "a typed word of a text that an answer put aside is kept";
    for org in [false, true] {
        let steps = super::examples::saved_again_after_answer(false);
        run_case(org, Start::Both, false, &steps, Want::Nothing, true).unwrap();
        assert!(
            last_count(KEPT) > 0,
            "org {org}: the typed word was not judged"
        );
    }
}

/// Assures that a save in two halves after the answer acted is judged as an
/// edit of the file, not as the asked text put aside again.
#[test]
fn a_second_half_after_the_answer_acted_is_no_text_put_aside_again() {
    const AGAIN: &str = "a text that an answer put aside is saved again before the end of its job";
    let steps = vec![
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
            fault: Fault::Never,
        },
        Action::Release {
            at: 0,
            fault: Fault::None,
        },
        Action::Answer {
            at: 0,
            pick: 0,
            agent: false,
            old: false,
        },
        Action::Settle,
        Action::Save {
            buffer: 0,
            how: SaveHow::EmptyThenWrite,
        },
        Action::Finish { buffer: 0 },
    ];
    for org in [false, true] {
        run_case(org, Start::Both, false, &steps, Want::Nothing, true).unwrap();
        assert_eq!(last_count(AGAIN), 0, "org {org}: taken as put aside again");
    }
}

fn file_key() -> FileKey {
    FileKey::parse(FILE).unwrap()
}

fn first_text(lines: &[(usize, &str, Option<&str>)]) -> String {
    let line = |&(depth, text, id): &(usize, &str, Option<&str>)| OutlineLine {
        outside: Default::default(),
        depth,
        text: text.into(),
        shown: None,
        id: id.map(Into::into),
    };
    write_outline(&Outline {
        page: Some("p1".into()),
        title: Some("page".into()),
        lines: lines.iter().map(line).collect(),
        ..Outline::default()
    })
}

/// The vault and store before the first start, with two typed lines.
pub fn first_state(start: Start, ledger: &mut Ledger) -> (SimDisk, SimStore) {
    let side = match start {
        Start::PageOnly | Start::Upgraded | Start::BaseNotKnown | Start::BaseNoPage => Side::Holon,
        _ => Side::Editor,
    };
    let (a, b) = (ledger.type_word(side, false), ledger.type_word(side, false));
    ledger.entered([&a, &b]);
    // Without an id in the file; the store has it only at an `Idless` start.
    let c = ledger.type_word(Side::Editor, false);
    let mut disk = SimDisk::default();
    let mut store = SimStore::default();
    match start {
        Start::FileOnly | Start::Both | Start::NotesLost | Start::Idless | Start::IdlessNoBase => {
            disk.create(
                FILE,
                &first_text(&[(0, &a, Some("l1")), (1, &b, Some("l2")), (0, &c, None)]),
            );
            ledger.entered([&c]);
        }
        Start::Upgraded | Start::BaseNotKnown | Start::BaseNoPage => {
            disk.create(
                FILE,
                &first_text(&[(0, &a, Some("l1")), (1, &b, Some("l2"))]),
            );
        }
        Start::PageOnly => {}
    }
    if start != Start::FileOnly {
        let mut page = Block::new_text(page_id(), root(), "page");
        page.set_page(true);
        if is_org() {
            page.properties
                .insert("title".into(), Value::String("page".into()));
        }
        let line = |id: &str, parent: EntityUri, text: &str| BlockWrite::Create {
            block: Box::new(StoredBlock {
                block: Block::new_text(EntityUri::block(id), parent.clone(), text),
                place: Place {
                    parent,
                    after: None,
                },
            }),
            moved_from: None,
        };
        let mut writes = vec![
            BlockWrite::Create {
                block: Box::new(StoredBlock {
                    block: page,
                    place: Place {
                        parent: root(),
                        after: None,
                    },
                }),
                moved_from: None,
            },
            line("l1", page_id(), &a),
            line("l2", EntityUri::block("l1"), &b),
        ];
        if matches!(start, Start::Idless | Start::IdlessNoBase) {
            writes.push(BlockWrite::Create {
                block: Box::new(StoredBlock {
                    block: Block::new_text(EntityUri::block("l3"), page_id(), &c),
                    place: Place {
                        parent: page_id(),
                        after: Some(EntityUri::block("l1")),
                    },
                }),
                moved_from: None,
            });
        }
        assert!(matches!(store.change(&[], &writes), Applied::Done(_)));
        store.told.clear();
    }
    (disk, store)
}

/// The record of the one file that a start of this kind finds.
pub fn first_record(start: Start, disk: &SimDisk, store: &SimStore) -> Option<FileRecord> {
    let text: Arc<str> = disk.text(FILE)?.into();
    let (base, version, format, taken_in, owes) = match start {
        Start::Upgraded => (
            Base::Known { text, stamp: None },
            None,
            None,
            Some(TakenText::NotKnown),
            BTreeSet::from([Owed::Rows, Owed::Images]),
        ),
        Start::BaseNotKnown | Start::BaseNoPage | Start::IdlessNoBase => (
            match start {
                Start::BaseNoPage => Base::Known {
                    text: "garbled".into(),
                    stamp: None,
                },
                _ => Base::NotKnown(Reason("the saved base is damaged".into())),
            },
            Some(store.mem.version_text()),
            Some(format().version()),
            None,
            BTreeSet::new(),
        ),
        _ => return None,
    };
    Some(FileRecord {
        file: file_key(),
        page: page_id(),
        base,
        base_file: None,
        old_title: None,
        store: version,
        stored: None,
        paired: !matches!(start, Start::Upgraded),
        format,
        saved: None,
        over: BTreeMap::new(),
        being_taken_in: taken_in,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        home_unread: false,
        waits: Vec::new(),
        owes,
    })
}

/// The names under which a step with a block of lines is counted.
fn block_names(action: &Action) -> Option<Vec<String>> {
    let names = |who: &str, what: &str, n: usize| vec![format!("{who} {what} {n}")];
    let moves = |who: &str, n: usize, to: To| {
        vec![format!("{who} moves {n}"), format!("{who} moves {to:?}")]
    };
    match *action {
        Action::Type { op, .. } => match op {
            TextOp::MoveBlock { n, to } => Some(moves("file", n, to)),
            TextOp::DeleteBlock(n) => Some(names("file", "deletes", n)),
            TextOp::AddBlock(n) => Some(names("file", "adds", n)),
            TextOp::CutBlock(n) => Some(names("file", "cuts", n)),
            TextOp::CopyBlock(n) => Some(names("file", "copies", n)),
            TextOp::InsertCut => Some(vec!["file inserts what it cut".into()]),
            _ => None,
        },
        Action::Holon { op, .. } => match op {
            HolonOp::MoveBlock { n, to } => Some(moves("Holon", n, to)),
            HolonOp::DeleteBlock(n) => Some(names("Holon", "deletes", n)),
            HolonOp::AddBlock(n) => Some(names("Holon", "adds", n)),
            _ => None,
        },
        _ => None,
    }
}

/// What random cases must reach, each at least one time in a full run.
fn random_must() -> Vec<String> {
    let mut must = Vec::new();
    for who in ["file", "Holon"] {
        must.extend((1..=3).map(|n| format!("{who} moves {n}")));
        must.extend(TOS.map(|to| format!("{who} moves {to:?}")));
        must.extend([2, 3].map(|n| format!("{who} deletes {n}")));
        must.extend([2, 3].map(|n| format!("{who} adds {n}")));
    }
    must.extend([1, 2].map(|n| format!("file cuts {n}")));
    must.extend([1, 2].map(|n| format!("file copies {n}")));
    must.push("file inserts what it cut".into());
    let judged = [
        places::HOLON_ALONE,
        places::FILE_ALONE,
        places::BOTH,
        places::PAIRS_OF_BOTH,
        places::IN_A_RING,
        places::BESIDE_A_RING,
    ];
    must.extend(judged.map(String::from));
    must.push("O4 excused: a new line in a text whose mark was saved".into());
    must
}

fn move_block() -> impl Strategy<Value = (usize, To)> {
    (1..=3usize, prop::sample::select(TOS.to_vec()))
}

/// The page gets three neighbours; then the person opens the file, edits one
/// block and saves; Holon may edit a block at the same time.
fn block_steps() -> impl Strategy<Value = Vec<Action>> {
    let text = prop_oneof![
        5 => move_block().prop_map(|(n, to)| TextOp::MoveBlock { n, to }),
        1 => (2..=3usize).prop_map(TextOp::DeleteBlock),
        1 => (2..=3usize).prop_map(TextOp::AddBlock),
    ];
    let block = prop_oneof![
        5 => move_block().prop_map(|(n, to)| HolonOp::MoveBlock { n, to }),
        1 => (2..=3usize).prop_map(HolonOp::DeleteBlock),
    ];
    let in_holon = prop::option::weighted(0.4, (block, 0..8usize, 0..8usize));
    (0..BUFFERS, text, 0..8usize, 0..8usize, in_holon).prop_map(
        |(buffer, op, at, other, in_holon)| {
            let text = |op, at, other| Action::Type {
                buffer,
                op,
                at,
                other,
            };
            let save = Action::Save {
                buffer,
                how: SaveHow::InPlace,
            };
            let mut steps = vec![
                Action::Open { buffer },
                text(TextOp::AddBlock(3), other, 0),
                save.clone(),
                Action::Settle,
                Action::Open { buffer },
                text(op, at, other),
            ];
            steps.extend(in_holon.map(|(op, at, other)| Action::Holon { op, at, other }));
            steps.push(save);
            steps
        },
    )
}

/// The person cuts lines and saves, and puts them behind another line and
/// saves; Holon reads the file between the two saves or not.
fn cut_steps() -> impl Strategy<Value = Vec<Action>> {
    let between = prop::option::of(prop::sample::select(vec![Action::Settle, Action::Rest]));
    (0..BUFFERS, 1..=2usize, 0..8usize, 0..8usize, between).prop_map(
        |(buffer, n, from, to, between)| {
            let text = |op, at| Action::Type {
                buffer,
                op,
                at,
                other: 0,
            };
            let save = Action::Save {
                buffer,
                how: SaveHow::InPlace,
            };
            let mut steps = vec![
                Action::Open { buffer },
                text(TextOp::CutBlock(n), from),
                save.clone(),
            ];
            steps.extend(between);
            steps.extend([text(TextOp::InsertCut, to), save]);
            steps
        },
    )
}

/// Both sides set the keyword of one line, and neither knows of the other.
fn keyword_steps() -> impl Strategy<Value = Vec<Action>> {
    (0..BUFFERS, 0..8usize, 0..8usize, 0..8usize).prop_map(|(buffer, at, other, in_holon)| {
        vec![
            Action::Settle,
            Action::Open { buffer },
            Action::Type {
                buffer,
                op: TextOp::SetTask,
                at,
                other,
            },
            Action::Holon {
                op: HolonOp::SetTask,
                at,
                other: in_holon,
            },
            Action::Save {
                buffer,
                how: SaveHow::InPlace,
            },
        ]
    })
}

/// A page with more lines, at rest.
fn grown() -> impl Strategy<Value = Vec<Action>> {
    let list = |at| Action::Type {
        buffer: 0,
        op: TextOp::AddBlock(3),
        at,
        other: 0,
    };
    prop::collection::vec(0..8usize, 1..3).prop_map(move |lists| {
        let mut steps = vec![Action::Open { buffer: 0 }];
        steps.extend(lists.into_iter().map(list));
        steps.push(Action::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        });
        steps.push(Action::Rest);
        steps
    })
}

/// `org`: the file is an org file. `strict`: a step that finds nothing to do is
/// a fault of the case.
pub fn run_case(
    org: bool,
    start: Start,
    no_swap: bool,
    actions: &[Action],
    want: Want,
    strict: bool,
) -> Result<Vec<Found>, String> {
    run_steps(
        org,
        start,
        no_swap,
        actions,
        want,
        strict,
        false,
        &mut |_| {},
    )
}

/// `drawn`: before a step that finds nothing to do come the steps that it
/// needs. `watch` sees the case after each step and at its end.
#[allow(clippy::too_many_arguments)]
fn run_steps(
    org: bool,
    start: Start,
    no_swap: bool,
    actions: &[Action],
    want: Want,
    strict: bool,
    drawn: bool,
    watch: &mut dyn FnMut(&Case<'_>),
) -> Result<Vec<Found>, String> {
    use_org(org);
    super::oracle::forget_copies();
    let mut ledger = Ledger::default();
    let (mut disk, store) = first_state(start, &mut ledger);
    disk.no_swap = no_swap;
    let hub = Hub::default();
    let sim = SimPorts { hub: hub.clone() };
    let ports = Ports {
        files: &sim,
        store: &sim,
        records: &sim,
        follow: &sim,
        format: format(),
        merge: &MERGE,
    };
    let record = first_record(start, &disk, &store);
    let mut world = World::new(ports, hub, disk, store, file_key());
    let quiet = (start == Start::Upgraded).then(|| {
        let text = world.disk.text(FILE).unwrap().to_string();
        (text, world.disk.inode_of(FILE).unwrap())
    });
    world.linked = record.is_some();
    world.recorded = record.is_some();
    world.removal.file_named = record.is_some();
    world.records.disk.files.extend(record);
    if start == Start::NotesLost {
        world.records.disk.notes_lost = Some(Reason("the notes file is damaged".into()));
        world.records.disk.damaged = super::case::damaged_rows(2);
    }
    world.counts.add(format!("start {start:?}"));
    if no_swap {
        world.counts.add("disk without an exchange of names");
    }
    let hidden_before = hidden_values(&world.store, &page_id());
    let mut case = Case {
        world,
        ledger,
        buffers: vec![None; BUFFERS],
        half: vec![None; BUFFERS],
        typed_holon: false,
        typed_file: false,
        restarted: true,
        faults: 0,
        page_was_damaged: false,
        missed: false,
        slow: false,
        failed: BTreeSet::new(),
        fault_notices: Vec::new(),
        notices_at_rest: Vec::new(),
        expect: None,
        hidden_before,
        plain: BTreeMap::new(),
        plain_gone: false,
        dropped: BTreeSet::new(),
        made_again: BTreeSet::new(),
        file_went: None,
        bad: false,
        told_copies: BTreeSet::new(),
        never: false,
        refuses: false,
        asked_before: Vec::new(),
        answered: None,
        reads_at_answer: 0,
        answer_waits: false,
        at_answer: None,
        discarded: None,
        discarded_again: BTreeSet::new(),
        forgotten: None,
        older_edits: BTreeSet::new(),
        late_slot: [false; BUFFERS],
        late_in_slot: false,
        only_slot: BTreeSet::new(),
        unread_held: Vec::new(),
        remembered: BTreeMap::new(),
        remembered_parents: BTreeMap::new(),
        remembered_order: Vec::new(),
        over_old: (0, BTreeSet::new()),
        answer_beside_edit: false,
        noted_put_back: BTreeSet::new(),
        marked_back: BTreeSet::new(),
        file_deleted: BTreeSet::new(),
        back_seen: None,
        common_heads: Default::default(),
        marked_lines: BTreeSet::new(),
        overs: Default::default(),
        over_shown: BTreeMap::new(),
        deleted_over: BTreeSet::new(),
        shown_texts: String::new(),
        sides: Sides::default(),
        last_saves: LastSaves::default(),
        back_unshown: BTreeSet::new(),
        page_saves: Vec::new(),
        made_page: Vec::new(),
        before_half: Default::default(),
        half_gone: Default::default(),
        back_in_half: Default::default(),
        emptied: Default::default(),
        older_only: BTreeMap::new(),
        older_values: BTreeMap::new(),
        older_extra: BTreeMap::new(),
        doubt: None,
        cut_state: None,
        given_up: BTreeSet::new(),
        cut_off: BTreeSet::new(),
        page_deleted: None,
        page_lives_by_save: false,
        life_told: false,
        person_deleted: None,
        common: Rows::default(),
        deleted_in: None,
        quiet,
        notes_lost: start == Start::NotesLost,
        copy_allowed: None,
        start_decided: BTreeSet::new(),
        copy_needed: BTreeSet::new(),
        deleted_bare: BTreeSet::new(),
        title_copies: BTreeSet::new(),
        no_old_text: None,
        older_differs: false,
        read_notice: None,
        deleted_slot: None,
        old_buffer_conflict: false,
        no_base_yet: None,
        old_mark: start == Start::Upgraded,
        moved_early: BTreeSet::new(),
        title_line_gone: false,
        quality: Vec::new(),
    };
    case.world.start();
    let mut seen: Vec<Notice> = Vec::new();
    let at_once = matches!(actions.first(), Some(Action::AtOnce));
    case.no_base_yet = case.starts_without_base();
    if start == Start::Upgraded {
        // Its record says that nobody knows the end of the last take-in.
        case.world.in_doubt = Some(super::driver::Doubt::Known(case.file_text()));
    }
    let mut result = if at_once { Ok(()) } else { case.rest() };
    seen.extend(case.notices_at_rest.iter().cloned());
    let mut waits_for_join = false;
    let mut idle: Vec<String> = Vec::new();
    // A drawn step can be put back once, behind the steps that it needs.
    let mut todo: VecDeque<(Action, bool)> =
        actions.iter().map(|step| (step.clone(), drawn)).collect();
    let mut taken = 0;
    while let Some((action, first_try)) = todo.pop_front() {
        if result.is_err() {
            break;
        }
        let action = &action;
        // A drawn edit finds an open program.
        if let (false, Action::Type { buffer, .. }) = (strict, action)
            && case.buffers[*buffer].is_none()
        {
            case.act(&Action::Open { buffer: *buffer });
        }
        let did = case.act(action);
        taken += 1;
        let ready = (first_try && !did)
            .then(|| needs(&case, action, taken))
            .flatten();
        if did {
            if org && super::contents::is_keyword(action) {
                let name = if matches!(action, Action::Holon { .. }) {
                    "Holon"
                } else {
                    "Type"
                };
                case.world
                    .counts
                    .add(format!("org: {name} changes a keyword"));
            }
            for name in step_names(action) {
                case.world.counts.add(name);
            }
        } else if strict {
            idle.push(format!("{action:?}"));
        } else if ready.is_none() {
            for name in step_names(action) {
                case.world.counts.add(format!("{NOTHING}{name}"));
            }
        }
        waits_for_join = !strict && case.world.waits_for_join();
        if waits_for_join {
            case.world.counts.add(super::page_deleted::WAITS_FOR_JOIN);
            break;
        }
        if let Some((first, between)) = ready {
            for name in step_names(action) {
                case.world.counts.add(format!("made ready: {name}"));
            }
            todo.insert(between.min(todo.len()), (action.clone(), false));
            for step in first.into_iter().rev() {
                assert!(!org || fits_org(&step), "{step:?} is no step of org");
                todo.push_front((step, false));
            }
        }
        if matches!(action, Action::Rest) {
            result = case.rest();
            seen.extend(case.notices_at_rest.iter().cloned());
        }
        watch(&case);
    }
    if result.is_ok() && !waits_for_join {
        result = case.rest();
        seen.extend(case.notices_at_rest.iter().cloned());
    }
    if result.is_ok() && !waits_for_join {
        result = case.slots_end();
    }
    watch(&case);
    let last = &case.notices_at_rest;
    if result.is_ok() {
        result = match want {
            Want::Nothing => Ok(()),
            Want::Has(what, has) if !seen.iter().any(has) => {
                Err(format!("no notice {what} at any rest: {seen:?}"))
            }
            Want::Lacks(what, has) if seen.iter().any(has) => {
                Err(format!("a notice {what} at a rest: {seen:?}"))
            }
            Want::Ends(what, has) if !seen.iter().any(has) || last.iter().any(has) => Err(format!(
                "the notice {what} was not shown and then gone: seen {seen:?}, at the end {last:?}"
            )),
            Want::Stays(what, has) if !last.iter().any(has) => {
                Err(format!("no notice {what} at the last rest: {last:?}"))
            }
            Want::Only(what, has) if last.len() != 1 || !last.iter().all(has) => Err(format!(
                "the one notice {what} is not all that stands at the last rest: {last:?}"
            )),
            Want::Has(..) | Want::Lacks(..) | Want::Ends(..) | Want::Stays(..) | Want::Only(..) => {
                Ok(())
            }
        };
    }
    case.trace_texts();
    if !idle.is_empty() {
        let rest = result.err().unwrap_or("the case is green".into());
        result = Err(format!(
            "these steps found nothing to do: {}\nwithout them: {rest}",
            idle.join(", ")
        ));
    }
    let result = result.map_err(|e| format!("{e}\n{}", case.world.last_steps()));
    for by in case.ledger.absent_by.values() {
        case.world.counts.add(format!("O1 excused: {by}"));
    }
    LAST_COUNTS.set(case.world.counts.0.clone());
    let mut counts = COUNTS.lock().unwrap();
    let all = counts.get_or_insert_with(Counts::default);
    for (what, n) in &case.world.counts.0 {
        *all.0.entry(what.clone()).or_default() += n;
    }
    for why in [Why::Removed, Why::OldBuffer, Why::OtherEditor, Why::Crash] {
        *all.0.entry(format!("excused {why:?}")).or_default() += case.ledger.count(why) as u64;
    }
    *all.0
        .entry("a program brought a word of Holon back, and another one saved over it".into())
        .or_default() += case.ledger.two_programs;
    *all.0
        .entry("a word of Holon gone before the core was told of it".into())
        .or_default() += case.ledger.not_told;
    *all.0
        .entry(super::oracle::BACK_AFTER_OLD_WINDOW.into())
        .or_default() += case.ledger.back_after_old_window;
    *all.0.entry(super::oracle::OLD_TYPING.into()).or_default() += case.ledger.old_typing;
    *all.0
        .entry(super::oracle::OWN_WRITE_DELETED.into())
        .or_default() += case.ledger.own_write_deleted;
    *all.0
        .entry(super::oracle::LATE_WORD_BACK.into())
        .or_default() += case.ledger.late_word_back;
    *all.0.entry(super::oracle::ID_TAKEN_OFF.into()).or_default() += case.ledger.id_taken_off;
    result.map(|()| case.quality)
}

thread_local! {
    static PANIC_AT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The edit that makes what this one takes away.
fn gives_first(step: &Action) -> Option<Action> {
    let mut step = step.clone();
    match &mut step {
        Action::Holon { op, .. } => {
            *op = match op {
                HolonOp::CutLast => HolonOp::Append,
                HolonOp::ClearShown => HolonOp::SetShown,
                HolonOp::BringBack => HolonOp::Delete,
                _ => return None,
            }
        }
        Action::Type { op, .. } => {
            *op = match op {
                TextOp::CutLast => TextOp::Append,
                TextOp::ClearShown => TextOp::SetShown,
                _ => return None,
            }
        }
        _ => return None,
    }
    Some(step)
}

/// The steps after which this one finds something to do, and how many drawn
/// steps come between them and it. `n` picks one of several ways.
fn needs(case: &Case, step: &Action, n: usize) -> Option<(Vec<Action>, usize)> {
    let typed = |buffer, op| Action::Type {
        buffer,
        op,
        at: n,
        other: 0,
    };
    let holon = |op| Action::Holon {
        op,
        at: n,
        other: 0,
    };
    let saved = |op, how| vec![typed(0, op), Action::Save { buffer: 0, how }];
    let live = case.world.store.mem.is_live(&page_id());
    let edit = || match n % 2 {
        0 if live => vec![holon(HolonOp::Edit)],
        _ => saved(TextOp::Edit, SaveHow::InPlace),
    };
    let between = n % 3;
    let ready = match *step {
        Action::Finish { buffer } => {
            let how = [SaveHow::EmptyThenWrite, SaveHow::DeleteCreate][n % 2];
            let save = Action::Save { buffer, how };
            (vec![typed(buffer, TextOp::Edit), save], between)
        }
        Action::Undo { buffer } => (vec![typed(buffer, TextOp::Edit)], between),
        Action::PageBack if live => (vec![Action::DeletePage], between),
        Action::DeleteFile if live && n % 2 == 0 => (vec![Action::DeletePage], between),
        Action::DeleteFile if live => {
            let until = Action::RunUntil(Kind::Change);
            (vec![holon(HolonOp::Edit), until], 0)
        }
        Action::EndLate { .. } => {
            let kind = FAULT_KINDS[n % FAULT_KINDS.len()];
            (fault_of(kind, Fault::Late), between)
        }
        Action::Answer { .. } => {
            let mut steps = saved(TextOp::Garble, SaveHow::InPlace);
            steps.push(Action::Settle);
            (steps, 0)
        }
        Action::Close { .. } => {
            let mut steps = vec![Action::Open { buffer: 0 }, holon(HolonOp::Edit)];
            steps.extend(saved(TextOp::Delete, SaveHow::InPlace));
            steps.push(Action::Settle);
            (steps, 0)
        }
        Action::Deliver { .. } | Action::Lose { .. } => (edit(), 0),
        Action::Release { .. } => {
            let mut steps = Vec::new();
            if case.world.inbox.is_empty() {
                steps = edit();
            }
            steps.push(Action::Deliver {
                at: 0,
                double: false,
            });
            (steps, 0)
        }
        Action::RunUntil(kind) | Action::ReleaseKind { kind, .. } => {
            let mut steps = fault_of(kind, Fault::None);
            steps.pop();
            (steps, 0)
        }
        // The first line gets the children that go out.
        Action::Type {
            buffer,
            op: TextOp::MoveBlock { n, to: To::Out },
            ..
        } => {
            let child = Action::Type {
                buffer,
                op: TextOp::AddChild,
                at: 0,
                other: 0,
            };
            (vec![child; n], 0)
        }
        Action::Holon {
            op: HolonOp::MoveBlock { n, to: To::Out },
            ..
        } => {
            let child = Action::Holon {
                op: HolonOp::AddChild,
                at: 0,
                other: 0,
            };
            (vec![child; n], 0)
        }
        _ => (vec![gives_first(step)?], between),
    };
    Some(ready)
}

/// The step is an edit that only org has.
fn only_org(step: &Action) -> bool {
    let step = format!("{step:?}");
    [
        "BoldWord",
        "DESCRIPTION",
        "OnlyOrg",
        "PageTop",
        "PageSecond",
        "PagePlain",
    ]
    .iter()
    .any(|word| step.contains(word))
}

/// Before the name of a step that found nothing to do.
const NOTHING: &str = "nothing to do: ";

/// The names under which a step is counted.
fn step_names(step: &Action) -> Vec<String> {
    let kind = |of: &dyn Debug| {
        let text = format!("{of:?}");
        text.split([' ', '(', '{']).next().unwrap().to_string()
    };
    let more = match step {
        Action::Holon { op, .. } => Some(format!("holon {}", kind(op))),
        Action::Type { op, .. } => Some(format!("type {}", kind(op))),
        Action::Save { how, .. } => Some(format!("save {}", kind(how))),
        _ => None,
    };
    [format!("action {}", kind(step))]
        .into_iter()
        .chain(more)
        .chain(block_names(step).into_iter().flatten())
        .collect()
}

/// The step has no outline text, mark or keyword of its own.
fn fits_org(step: &Action) -> bool {
    not_in_org(step).is_none()
}

/// The word for which the step is no step of an org case.
fn not_in_org(step: &Action) -> Option<&'static str> {
    let step = format!("{step:?}");
    [
        // Whole lines in the outline's own form.
        "Text {",
        // A place in the outline text of a page.
        "PartEnds",
        "PartBytes",
        // The line stands two times until the first one goes.
        "CopyBlock",
        "TypedName",
        "OnlyOutline",
    ]
    .into_iter()
    .find(|word| step.contains(word))
}

/// In how many random cases each count came up, and how often in all.
#[derive(Default)]
struct RandomCounts {
    cases: u64,
    sums: BTreeMap<String, (u64, u64)>,
}

impl RandomCounts {
    /// An edit is counted also for its format.
    fn add(&mut self, case: &BTreeMap<String, u64>, form: &str) {
        self.cases += 1;
        for (what, n) in case.iter().filter(|(_, n)| **n > 0) {
            let step = what.strip_prefix(NOTHING).unwrap_or(what);
            let edit = step.starts_with("holon ") || step.starts_with("type ");
            let of_form = edit.then(|| format!("{what}, {form}"));
            for name in [what.clone()].into_iter().chain(of_form) {
                let sum = self.sums.entry(name).or_default();
                *sum = (sum.0 + 1, sum.1 + n);
            }
        }
    }

    fn times(&self, what: &str) -> u64 {
        self.sums.get(what).map_or(0, |(_, times)| *times)
    }

    /// The steps that found nothing to do more often than something.
    fn mostly_nothing(&self) -> Vec<String> {
        let steps = self
            .sums
            .iter()
            .filter_map(|(what, (_, nothing))| Some((what.strip_prefix(NOTHING)?, *nothing)));
        steps
            .map(|(what, nothing)| (what, self.times(what), nothing))
            .filter(|(_, did, nothing)| nothing > did)
            .map(|(what, did, nothing)| format!("{what}: did {did}, nothing to do {nothing}"))
            .collect()
    }
}

#[test]
fn a_step_that_did_less_than_it_found_nothing_to_do_is_told() {
    let mut counts = RandomCounts::default();
    let nothing = |what: &str| format!("{NOTHING}{what}");
    let first = [
        ("half".into(), 2),
        (nothing("half"), 1),
        (nothing("never"), 1),
        ("zero".into(), 0),
        ("holon Edit".into(), 2),
    ];
    counts.add(&BTreeMap::from(first), "outline");
    let second = [
        (nothing("half"), 1),
        ("less".into(), 1),
        (nothing("holon Edit"), 1),
    ];
    counts.add(&BTreeMap::from(second), "org");
    counts.add(&BTreeMap::from([(nothing("less"), 2)]), "org");
    assert_eq!(counts.cases, 3);
    assert_eq!(counts.sums["half"], (1, 2));
    assert_eq!(counts.sums[&nothing("half")], (2, 2));
    assert!(!counts.sums.contains_key("zero"));
    let told = [
        "holon Edit, org: did 0, nothing to do 1",
        "less: did 1, nothing to do 2",
        "never: did 0, nothing to do 1",
    ];
    assert_eq!(counts.mostly_nothing(), told);
}

/// [`run_case`]; a panic is a red with its place.
pub fn run_checked(
    org: bool,
    start: Start,
    no_swap: bool,
    actions: &[Action],
    want: Want,
    strict: bool,
) -> Result<Vec<Found>, String> {
    panic_is_red(|| run_case(org, start, no_swap, actions, want, strict))
}

pub fn run_drawn(
    org: bool,
    start: Start,
    no_swap: bool,
    actions: &[Action],
) -> Result<Vec<Found>, String> {
    panic_is_red(|| {
        run_steps(
            org,
            start,
            no_swap,
            actions,
            Want::Nothing,
            false,
            true,
            &mut |_| {},
        )
    })
}

/// [`run_checked`] with each step strict, and `watch` as in [`run_steps`].
pub fn run_watched(
    org: bool,
    start: Start,
    actions: &[Action],
    watch: &mut dyn FnMut(&Case<'_>),
) -> Result<Vec<Found>, String> {
    panic_is_red(|| {
        run_steps(
            org,
            start,
            false,
            actions,
            Want::Nothing,
            true,
            false,
            watch,
        )
    })
}

fn panic_is_red(run: impl FnOnce() -> Result<Vec<Found>, String>) -> Result<Vec<Found>, String> {
    std::panic::catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|panic| {
        let at = PANIC_AT.take();
        let steps = STEPS_AT_PANIC.take();
        Err(format!("panic at {at}: {}\n{steps}", panic_text(&*panic)))
    })
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .expect("a panic carries a text")
}

#[test]
fn no_typed_word_is_lost_and_both_sides_agree_at_rest() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        PANIC_AT.set(info.location().map(ToString::to_string).unwrap_or_default());
    }));
    let mut red: Vec<String> = Vec::new();
    let mut examples: Vec<(String, Start, Vec<Action>, Want)> = super::examples::static_examples()
        .into_iter()
        .chain(super::fault_cases::fault_cases())
        .chain(super::fault_cases::pasted_above_unknown())
        .chain(super::contents::cases())
        .map(|(name, start, steps, want)| (name.to_string(), start, steps, want))
        .chain(super::fault_cases::stops_at_each_byte())
        .chain(super::block_cases::block_cases())
        .chain(super::examples::older_records())
        .chain(super::lost_words::cases())
        .chain(super::words_back::cases())
        .chain(super::drawn::cases())
        .collect();
    for kind in FAULT_KINDS {
        for fault in FAULTS {
            let mut steps = fault_of(kind, fault);
            steps.push(Action::Rest);
            let name = format!("{kind:?} ends {fault:?}");
            examples.push((name, Start::Both, steps, Want::Nothing));
        }
    }
    // The first take-in and the first write, each with every end and a stop
    // before and after it.
    for (start, kind) in [
        (Start::FileOnly, Kind::Apply),
        (Start::PageOnly, Kind::FreeSlot),
        (Start::PageOnly, Kind::Change),
    ] {
        for fault in FAULTS {
            let steps = vec![
                Action::AtOnce,
                Action::ReleaseKind { kind, fault },
                Action::Rest,
            ];
            let name = format!("the first {kind:?} ends {fault:?}");
            examples.push((name, start, steps, Want::Nothing));
        }
        let stop = |mut before: Vec<Action>, until| {
            before.extend([
                Action::RunUntil(until),
                Action::Crash { back: 0 },
                Action::Rest,
            ]);
            before
        };
        let done = Action::ReleaseKind {
            kind,
            fault: Fault::None,
        };
        for (when, steps) in [
            ("before", stop(vec![Action::AtOnce], kind)),
            ("after", stop(vec![Action::AtOnce, done], Kind::SaveRecords)),
        ] {
            let name = format!("a stop {when} the first {kind:?}");
            examples.push((name, start, steps, Want::Nothing));
        }
    }
    let seed = random_seed();
    println!(
        "SEEDS {seed} to {}: RANDOM_SEED={seed} gives these cases again",
        seed + RUNNERS as u64 - 1
    );
    let strict_rule = quality::strict_rule();
    let tally = Mutex::new(BTreeMap::new());
    let random_counts = Mutex::new(RandomCounts::default());
    // Per word of `not_in_org`, beside the number of the steps that stayed.
    let org_steps: Mutex<BTreeMap<&str, u64>> = Mutex::default();
    let random = |runner_at: usize| {
        let mut runner = TestRunner::new(Config {
            failure_persistence: None,
            max_shrink_iters: 300,
            rng_seed: RngSeed::Fixed(seed + runner_at as u64),
            ..Config::default()
        });
        let failed = Cell::new(false);
        runner
            .run(
                &(
                    prop::bool::weighted(0.33),
                    first_steps(),
                    prop::bool::weighted(0.2),
                    prop::bool::weighted(0.33),
                    prop::collection::vec(
                        prop_oneof![
                            13 => action().prop_map(|step| vec![step]),
                            1 => prop_oneof![6 => block_steps(), 2 => cut_steps(), 1 => keyword_steps()],
                        ],
                        1..52,
                    )
                    .prop_map(|parts| parts.concat()),
                ),
                |(org, (start, first), no_swap, at_once, actions)| {
                    let at_once = at_once.then_some(Action::AtOnce).into_iter().collect();
                    let mut steps = [at_once, first, actions].concat();
                    for step in steps.iter().filter(|_| org && !failed.get()) {
                        let word = not_in_org(step).unwrap_or("stays");
                        *org_steps.lock().unwrap().entry(word).or_default() += 1;
                    }
                    steps.retain(|step| if org { fits_org(step) } else { !only_org(step) });
                    let found = run_drawn(org, start, no_swap, &steps)
                        .map_err(|e| {
                            failed.set(true);
                            TestCaseError::fail(format!("org {org}: {e}"))
                        })?;
                    // The runner makes a red case smaller; those runs do not
                    // count.
                    if failed.get() {
                        return Ok(());
                    }
                    let form = if org { "org" } else { "outline" };
                    LAST_COUNTS.with_borrow(|case| random_counts.lock().unwrap().add(case, form));
                    if let Some((_, red)) = found.iter().find(|(q, _)| Some(*q) == strict_rule) {
                        failed.set(true);
                        return Err(TestCaseError::fail(format!("org {org}: {red}")));
                    }
                    let text = format!("org {org}, {start:?}, no_swap {no_swap}: {steps:?}");
                    quality::count(&mut tally.lock().unwrap(), &found, steps.len(), &text);
                    Ok(())
                },
            )
            .err()
            .map(|e| format!("random cases: {e}"))
    };
    let pieces: Vec<_> = examples
        .iter()
        .flat_map(|example| {
            [
                (example, false, false),
                (example, true, false),
                (example, false, true),
                (example, true, true),
            ]
        })
        .filter(|((_, _, steps, _), _, org)| {
            if *org {
                steps.iter().all(fits_org)
            } else {
                !steps.iter().any(only_org)
            }
        })
        .collect();
    let statics: Vec<OnceLock<Result<(), String>>> =
        pieces.iter().map(|_| OnceLock::new()).collect();
    let drawn = super::drawn_deletions::cases();
    let drawn_ends: Vec<OnceLock<Result<(), String>>> =
        drawn.iter().map(|_| OnceLock::new()).collect();
    let randoms: Vec<OnceLock<Option<String>>> = (0..RUNNERS).map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let begin = Instant::now();
    // The excuses, each with its fixed case of the fewest steps.
    let least_cases: Mutex<BTreeMap<String, (usize, String)>> = Mutex::default();
    let (static_end, random_begin) = (Mutex::new(Duration::ZERO), OnceLock::new());
    let work = || {
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if let Some(((name, start, steps, want), no_swap, org)) = pieces.get(at) {
                let result = run_checked(*org, *start, *no_swap, steps, *want, true)
                    .and_then(|found| quality::check_named(name, *org, &found));
                LAST_COUNTS.with_borrow(|case| {
                    let mut least = least_cases.lock().unwrap();
                    for what in case.keys().filter(|what| {
                        what.contains("excused: ")
                            || what.contains(" stood ")
                            || what.starts_with("a slot is told")
                            || what.contains("the older save in the slot")
                    }) {
                        let this = (steps.len(), name.clone());
                        let least = least.entry(what.clone()).or_insert_with(|| this.clone());
                        *least = this.min(least.clone());
                    }
                });
                statics[at].set(result).unwrap();
                let mut end = static_end.lock().unwrap();
                *end = begin.elapsed().max(*end);
            } else if let Some(case) = drawn.get(at - pieces.len()) {
                let end = super::drawn_deletions::run(case);
                drawn_ends[at - pieces.len()].set(end).unwrap();
                let mut end = static_end.lock().unwrap();
                *end = begin.elapsed().max(*end);
            } else if let Some(result) = randoms.get(at - pieces.len() - drawn.len()) {
                random_begin.get_or_init(|| begin.elapsed());
                result.set(random(at - pieces.len() - drawn.len())).unwrap();
            } else {
                return;
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(work);
        }
    });
    for (what, (steps, name)) in least_cases.into_inner().unwrap() {
        println!("least fixed case of \"{what}\": {steps} steps, \"{name}\"");
    }
    let random_time = begin.elapsed() - *random_begin.get().unwrap();
    for (((name, ..), no_swap, org), result) in pieces.iter().zip(statics) {
        let name = format!(
            "static example \"{name}\", no_swap {no_swap}{}",
            if *org { ", org" } else { "" }
        );
        match result.into_inner().unwrap() {
            Ok(()) => println!("GREEN {name}"),
            Err(e) => red.push(format!("RED {name}: {e}")),
        }
    }
    for ((n, why, ..), end) in drawn.iter().zip(drawn_ends) {
        let name = format!("static example \"a drawn deletion of the page, {n}\", {why:?}");
        match end.into_inner().unwrap() {
            Ok(()) => println!("GREEN {name}"),
            Err(e) => red.push(format!("RED {name}: {e}")),
        }
    }
    red.extend(
        randoms
            .into_iter()
            .filter_map(|result| result.into_inner().unwrap()),
    );
    let (lines, quality_red) = quality::report(
        &tally.into_inner().unwrap(),
        RUNNERS * Config::default().cases as usize,
    );
    for line in lines {
        println!("{line}");
    }
    red.extend(quality_red);
    println!(
        "{} static runs took {:.1} s, {RUNNERS} random runners took {:.1} s, {THREADS} threads",
        pieces.len() + drawn.len(),
        static_end.into_inner().unwrap().as_secs_f64(),
        random_time.as_secs_f64()
    );
    let random_counts = random_counts.into_inner().unwrap();
    for (what, (cases, times)) in &random_counts.sums {
        println!("random cases with \"{what}\": {cases}, {times} times");
    }
    println!(
        "steps of the random org cases, by the word that took them out: {:?}",
        org_steps.into_inner().unwrap()
    );
    println!(
        "random cases before the first red of their runner: {}",
        random_counts.cases
    );
    // A run of the fixed cases has one random case for each runner, and one
    // with an early red is red already.
    let full = random_counts.cases >= 1000;
    if full {
        let told = random_counts.mostly_nothing().into_iter();
        red.extend(told.map(|step| format!("the draw is weak, {step}")));
    }
    std::panic::set_hook(hook);
    let counts = COUNTS.lock().unwrap().take().unwrap_or_default();
    println!("counted ends: {:#?}", counts.0);
    let names: Vec<String> = [
        super::page_deleted::REMOVAL_RAN,
        super::page_deleted::HELD_BACK,
        super::page_deleted::CAME_BACK,
        super::page_deleted::NEVER_READ,
        super::page_deleted::NEW_FILE,
        super::page_deleted::ONLY_SLOT_NAMES_IT,
        super::page_deleted::WHOLE_LATER,
        super::page_deleted::STORE_BEHIND,
        super::page_deleted::MADE_LATER,
        super::page_deleted::READABLE_LATER,
        super::page_deleted::SAVE_STAYS,
        super::page_deleted::VALUE_OF_DELETED,
        super::page_deleted::PLACES_OF_DELETED,
        super::sides::SHOWN_IN_COPY_OF_DELETED,
        super::page_deleted::STOP_NEVER_READ,
        super::page_deleted::STOP_NO_BASE,
        super::rest::MADE_BEFORE_THE_START,
        super::rest::CUT_LINE_NAMED,
        super::rest::SIDES_WITHOUT_RECORDS,
        super::came::ANSWER_WITHOUT_ID,
        super::came::PAGE_IS_BACK,
        super::came::QUESTION_ENDED,
        super::case::OVER_BEFORE_ID,
        super::case::BACK_AS_WITHOUT_FILE,
        super::page_deleted::BOTH_DELETED,
        super::page_deleted::BACK_UNSEEN,
        super::page_deleted::SIGHT_LOST,
        super::page_deleted::TYPED_OVER_UNREAD,
        super::page_deleted::LINE_GOES_WITH_FILE,
        super::page_deleted::ANSWERED_TEXT_GOES,
        super::page_deleted::ROWS_GO_WITH_PAGE,
        super::page_deleted::BAD_LINE_WITHOUT_FILE,
        super::sides::OLD_KEYWORD,
        super::page_deleted::SEEN_NOT_SAVED,
        super::page_deleted::ASKED_OLDER,
        super::page_deleted::STOP_WITHOUT_FILE,
        super::drawn::STOP_ASKED,
        super::drawn::STOP_NOT_ASKED_YET,
        super::page_deleted::LAST_SYNC_SAVED,
        "job TakeIn",
        "job WriteOut",
        "Change None",
        "Apply None",
        "excused Removed",
        "excused OldBuffer",
        "excused Crash",
        "start on an older store",
        "event lost",
        "gone_held_back",
        "emptied before the first take-in, held back",
        "a line that was put back stands beside its copy",
        "no-swap page off",
        "no-swap first part",
        "late write into the page",
        "late write into a slot",
        "a saved text goes away before Holon can read it",
        "user deletes the file while a write is open",
        "page the format cannot write",
        "notes lost shown",
        "Apply Stale",
        "apply_decided after 3 Stale",
        "apply_decided Ok(None)",
        "apply_decided Ok(None) then a copy",
        "View Before after Done",
        "late end",
        "RemoveSlot None",
        "hung call ends at a rest",
        "restart because a call hangs",
        "stop comes to rest",
        "stop with an open write",
        "stop cut off by its time limit",
        "close a line notice",
        "answer AcceptRemoval",
        "answer on versions from before an edit",
        "page cut in a letter at a rest",
        "refused Emptied",
        "refused NoPage",
        "refused DiskRefuses",
        "refused CutInLetter",
        "refused CannotWrite",
        "Refused NoPath came",
        "Refused SecondNameOfSlot came",
        super::driver::READ_BACK_DIFFERS,
        super::rest::SIDES_AFTER_A_RESTART,
        super::rest::SLOW_IN_TIME,
        "rows followed",
        "values of one side judged",
        "values of one side beside the other",
        "disk SecondName",
        "disk NotStill",
        "disk PartUnreadable",
        "a file at the path of a page without a file goes",
        "the disk refuses a free slot for a page without a file",
        "a new save in the slot that was saved first, beside another new slot text",
        "two saves of a line that Holon changed after the last program opened the page",
        "O4 excused: two programs saved one line, and one shows it without an id",
        "disk PageOpen",
        "a word of Holon gone before the core was told of it",
        "a word goes from a slot before the core could take it",
        "an older store forgets an answer that an edit in Holon put aside",
        "a line with which a file came off is saved into its slot again",
        "an answer changed the page before the next save or end",
        "a save lacks a line that both texts of the saved record have, after a lost base",
        "Holon brings a line back beside a line of the page without an id",
        "answer RewriteFromStore",
        "an answer is forgotten at the end of the process",
        "a forgotten answer has its question again",
        "a save of the records of an answer failed",
        "a page is damaged before the job of an answer ends",
        "a deleted line of an older store is put back",
        "another text after a take-in in doubt",
        "stop without an old text",
        "stop before the first take-in, without an old text",
        "stop before the first listing, no file yet",
        "a moved line without an id stands two times",
        super::rest::CHANGED_TWICE,
        "O4 excused: the mark of the version before",
        "a deleted line is live again",
        "a line that Holon brought back is deleted again",
        "O4 excused: a late write into a slot changes a line that the store has in another form",
        "a line of the saved base is saved again after a lost base",
        "a line of the saved open write is saved again after a lost base",
        "the text with which a file came off is saved into its slot",
        "a refusal of a page of the store has its question",
        "a refusal of a page that the store lacks",
        "O4 excused: an older store",
        "O4 excused: the page went at a start",
        "O4 excused: an earlier start named the copy of the page",
        "O4 excused: the page came back after a start that found it deleted",
        "O4 excused: a text waits in a slot whose row is lost",
        "places not judged: the page went at a start with older records",
        "O4 excused: a value that the store shows in part is replaced in the file",
        "O4 excused: no base before the first take-in",
        "O4 excused: a page that only the file had, before its first good take-in",
        "a late write into a slot beside a half save",
        "a save after a late write into a slot",
        "a line typed over in a slot, deleted and brought back in Holon",
        "a line typed over in the page, deleted and brought back in Holon",
        "a second half writes a word that its first half took out",
        "typed over while the page is off its path",
        super::case::OLD_TEXT_AT_FREE_PATH,
        super::case::OPENED_EMPTY,
        super::oracle::BACK_AFTER_OLD_WINDOW,
        super::case::OLD_TEXT_AFTER_DELETED_FILE,
        super::case::TAKEN_OUT_THEN_DELETED,
        super::case::KEEP_FAILED_THEN_SAVED,
        super::case::WORD_CUT_OFF,
        super::case::OLD_TEXT_IN_SLOT,
        super::case::OTHER_WORD_IN_SLOT,
        super::case::TAKEN_OUT_UNSEEN,
        super::case::OLD_TEXT_AFTER_DELETION,
        super::case::SAVE_UNDER_WRITE,
        "typed over in a late write beside a half save",
        "lines that only an older store has are back",
        "stop before the first take-in, beside an open write",
        "a read of an answer failed",
        "a saved record names a version of the store",
        "a program brought a word of Holon back, and another one saved over it",
        "a text with an id two times deletes a line",
        "an answer waits, and a refusal stands after it",
        super::ends::BACK_NOT_SAVED,
        "a line that Holon brought back goes again: only its deletion was saved",
        "the store goes back over a slot text alone",
        "the store goes back over a slot text and the last sync",
        "an end of the process beside a kept copy",
        "a pasted line that Holon deleted is live again",
        "a crash forgets a mark of a file without a record",
        "a write has a word that only a save before it had",
        "another program saves over a word in a slot before any read of it",
        "Holon brings a line back that an old buffer saved over",
        super::case::OVER_PART_AGAIN,
        "O4 excused: a deleted line in a text whose Apply had no known end",
        "O4 excused: a new line in a text whose mark was saved",
        "O4 excused: a new line in a text whose Apply had no known end",
        "Holon deletes a line after the Apply of its text failed",
        "a take-in without an Apply while the folder is gone is no base",
        super::ends::WRITE_NOT_READ,
        "a save over a page that the first half of another save emptied",
        super::rest::UNDONE_WORD,
        super::rest::OLDER_VALUE,
        super::rest::TYPED_THEN_HOLON,
        super::rest::TYPED_IN_COPY,
        super::rest::BARE_OVER,
        super::rest::OLD_WINDOW_NO_ID,
        super::rest::TYPED_OVER_IN_A_NEW_LINE,
        super::ends::BACK_BESIDE_NEW_LINE,
        super::rest::NO_TITLE_LINE,
        super::rest::HIDDEN_NOT_BACK,
        super::rest::HIDDEN_NOT_BACK_PAGE,
        super::rest::NOTED_BEFORE,
        super::rest::NOTED_THEN_DELETED,
        super::rest::NOTED_THEN_DELETED_AGAIN,
        super::rest::BESIDE_REFUSED,
        super::unknown_end::PASTED_ABOVE_UNKNOWN,
        super::case::UNREAD_LINE_TYPED_OVER,
        super::case::ONLY_THE_RECORD_HAS_IT,
        super::rest::TYPED_WORD_LAST,
        super::rest::WORD_SAVED_AGAIN,
        super::rest::SAVED_AGAIN_OVER_IN_STEP,
        super::rest::OLD_BUFFER_NO_COPY,
        super::sides::SHOWN_SYNCED_OVER_SLOT,
        super::sides::KEYWORD_SYNCED_OVER_SLOT,
        super::sides::TITLE_BEHIND_A_HANG,
        super::rest::ANSWERS_WAIT,
        super::rest::IN_A_NEW_LINE,
        super::case::BARE_CHANGED_BY_BOTH,
        super::case::CHANGED_BESIDE_ITS_ID,
        super::case::NEW_LINE_OF_TWO_LENGTHS,
        super::case::NEW_LINE_BELOW_A_DELETED,
        super::case::COPY_TAKES_THE_ID,
        super::oracle::OLD_TYPING,
        super::oracle::OWN_WRITE_DELETED,
        super::oracle::LATE_WORD_BACK,
        super::oracle::ID_TAKEN_OFF,
        "a save over a write that landed and whose end is not known",
        "a save over a word of a recorded write, beside a write without a record",
        super::notices::OLDER_LINE_BESIDE_WHOLE,
        super::notices::CUT_OFF_GIVEN_UP,
        super::notices::STORE_GIVEN_UP,
        super::notices::UNWRITABLE_IN_HELP,
        "a buffer that read a cut page is saved into a slot",
        "a text that an answer put aside is saved again before the end of its job",
        "a text that an answer put aside has only words of the last sync",
        "a typed word of a text that an answer put aside is kept",
        super::rest::VALUE_IN_LIST,
        super::rest::VALUE_ROW_LOST,
        super::rest::DELETED_VALUE_BACK,
        super::rest::CUT_COPY,
        "a deleted and made file is compared with the page from before",
        "a program saves a line without its id into its slot, then into the page",
        "a value of Holon goes with a crash before its save",
        "a program saves its last text over a word in the page that it never read",
        "damaged rows shown",
        "a word waits in a slot that a notice names",
        "the core sees a damaged page",
        "a take-in that landed saves its text while the page is damaged",
        "the damaged line is gone, the core sees a whole page",
        "a rest after a damaged page has the jobs of one more changed side",
        "a text with an id two times replaces a value shown in part",
        "a late write into a slot beside a page cut in a letter",
        "a title of a slot beside another one of Holon is kept",
        "a call that hung since an earlier rest ends",
        super::case::UNREAD_SAVE_GOES,
        super::case::OTHER_WORD_EMPTIED,
        super::case::OLD_TEXT_IS_OPEN_BASE,
        super::notices::ASKED_TEXT_IN_HALF,
        super::notices::QUESTION_AGAIN,
        super::rest::HUNG_SLOT_TAKEN_LATE,
    ]
    .into_iter()
    .map(String::from)
    .chain(
        [
            "FileOnly",
            "PageOnly",
            "Both",
            "Upgraded",
            "NotesLost",
            "BaseNotKnown",
            "BaseNoPage",
            "Idless",
            "IdlessNoBase",
        ]
        .map(|s| format!("start {s}")),
    )
    .chain(
        [
            "AtOnce",
            "Odd",
            "Stop",
            "Answer",
            "Close",
            "EndLate",
            "Holon",
            "Open",
            "Type",
            "Undo",
            "Save",
            "Finish",
            "Late",
            "DeleteFile",
            "Deliver",
            "Lose",
            "WatchLost",
            "Release",
            "ReleaseKind",
            "RunUntil",
            "Crash",
            "FolderGone",
            "DamageRows",
            "DamagePage",
            "CutSlots",
            "Settle",
            "Advance",
            "Sleep",
            "Rest",
        ]
        .map(|s| format!("action {s}")),
    )
    .chain(
        [
            "Edit",
            "AddAfter",
            "AddChild",
            "Delete",
            "BringBack",
            "Move",
            "MoveUnder",
            "SetShown",
            "SetHidden",
            "EditBold",
            "BoldWord",
            "SetTask",
            "SetPart",
            "SetUnseen",
            "EditBad",
            "Title",
        ]
        .map(|s| format!("holon {s}")),
    )
    .chain(
        [
            "Edit",
            "Add",
            "AddChild",
            "Delete",
            "Unwrap",
            "MoveUnder",
            "StripId",
            "Paste",
            "PasteMore",
            "Append",
            "Retype",
            "Garble",
            "EditBold",
            "SetTask",
            "TypedName",
            "Title",
            "SetShown",
        ]
        .map(|s| format!("type {s}")),
    )
    .chain(["InPlace", "Rename", "DeleteCreate", "EmptyThenWrite"].map(|s| format!("save {s}")))
    .chain(
        FAULT_KINDS
            .iter()
            .flat_map(|kind| FAULTS.map(|fault| format!("{kind:?} {fault:?}"))),
    )
    .chain(
        super::contents::RANDOM
            .map(String::from)
            .into_iter()
            .chain(random_must())
            .filter(|_| full),
    )
    .collect();
    let in_random: Vec<String> = super::contents::RANDOM
        .map(String::from)
        .into_iter()
        .chain(random_must())
        .collect();
    let is_step = |what: &String| {
        let first = what.split(' ').next().unwrap();
        ["action", "holon", "type", "save"].contains(&first) || in_random.contains(what)
    };
    let mut never = Vec::new();
    let (listed, mut zeros) = (names.len(), 0);
    for what in names {
        let no_random = full && random_counts.times(&what) == 0;
        if no_random {
            println!("no random case with \"{what}\"");
            zeros += 1;
        }
        if no_random && is_step(&what) || counts.get(&what) == 0 {
            never.push(what);
        }
    }
    if full {
        println!("names without a random case: {zeros} of {listed}");
    }
    never.sort();
    if !never.is_empty() {
        red.push(format!(
            "never came up, so the run tested nothing there: {never:?}"
        ));
    }
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n\n"));
}
