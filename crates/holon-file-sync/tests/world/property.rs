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
use holon_org_format::org_props;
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
    /// These stood together each time before a person helped a refusal.
    BeforeHelp(&'static str, fn(&[Notice]) -> bool),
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
        2 => (0..4usize).prop_map(|at| Action::CloseCopy { at }),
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

/// Assures that the rows of a file that Holon made come, though nobody edits
/// it: also when the process ends after the file came, before its record.
// Example, not a PBT: the two ways in which a first text becomes the base.
#[test]
fn the_first_write_of_a_file_brings_its_rows() {
    let shown = Action::Holon {
        op: HolonOp::SetShown,
        at: 0,
        other: 0,
    };
    let stop = [
        Action::RunUntil(Kind::Change),
        Action::ReleaseKind {
            kind: Kind::Change,
            fault: Fault::None,
        },
        Action::Crash { back: 0 },
    ];
    for then in [&[][..], &stop[..]] {
        for org in [false, true] {
            let steps = [&[Action::AtOnce, shown.clone()], then].concat();
            let mut end = (String::new(), None);
            run_watched(org, Start::PageOnly, &steps, &mut |case| {
                let file = case.world.disk.text(FILE).unwrap_or_default();
                end = (file.to_string(), case.world.followed.clone());
            })
            .unwrap_or_else(|e| panic!("{steps:?}, org {org}: {e}"));
            let (file, followed) = end;
            assert!(format().follows(&file_key(), &file).rows, "{file}");
            assert_eq!(followed, Some(file), "{steps:?}, org {org}");
        }
    }
}

/// Assures that a random red copied with `Maybe` steps takes the turns of the
/// help that the draw took: the ticks are the same.
#[test]
fn a_maybe_step_takes_as_many_ticks_as_the_step() {
    const EDIT: Action = Action::Holon {
        op: HolonOp::Edit,
        at: 0,
        other: 0,
    };
    let ticks = |steps: &[Action]| {
        let mut ticks = Vec::new();
        run_watched(false, Start::Both, steps, &mut |case| {
            ticks.push(case.ledger.tick);
        })
        .unwrap_or_else(|e| panic!("{steps:?}: {e}"));
        ticks
    };
    let plain = ticks(&[EDIT, EDIT, Action::Rest]);
    let maybe = ticks(&[Action::Maybe(&EDIT), Action::Maybe(&EDIT), Action::Rest]);
    assert_eq!(maybe, plain);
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
    let outline = Outline {
        page: Some("p1".into()),
        title: Some("page".into()),
        lines: lines.iter().map(line).collect(),
        ..Outline::default()
    };
    match is_org() {
        true => super::org::write_org_with_todo(&outline),
        false => write_outline(&outline),
    }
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
            let read = OrgFormat
                .parse(&file_key(), &first_text(&[]))
                .expect("a page without a line");
            let todo = read.blocks[0].block.properties[org_props::TODO_KEYWORDS].clone();
            page.properties
                .insert(org_props::TODO_KEYWORDS.into(), todo);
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
        base_young: false,
        over: BTreeMap::new(),
        being_taken_in: taken_in,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        home_unread: false,
        folder: None,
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

/// A world without a judge, before its first start. Without `second` the file
/// of the page is the only one of the vault.
pub fn with_world(org: bool, start: Start, second: bool, run: impl FnOnce(&mut World<'_>)) {
    use_org(org);
    let (disk, store) = first_state(start, &mut Ledger::default());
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
    let mut world = World::new(ports, hub, disk, store, file_key());
    if second {
        world.add_second();
    }
    run(&mut world);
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
    world.add_second();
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
        before_help: Vec::new(),
        expect: None,
        hidden_before,
        plain: BTreeMap::new(),
        plain_gone: false,
        dropped: BTreeSet::new(),
        made_again: BTreeSet::new(),
        file_went: None,
        bad: false,
        told_copies: BTreeSet::new(),
        wrong_notice: None,
        closed_copies: BTreeMap::new(),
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
        slot_saves: Vec::new(),
        ahead_of_records: BTreeSet::new(),
        unread_held: Vec::new(),
        remembered: BTreeMap::new(),
        remembered_parents: BTreeMap::new(),
        remembered_order: Vec::new(),
        over_old: (0, BTreeSet::new()),
        records_went_back: false,
        before_move: None,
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
        saved_without_base: None,
        stay_closed: BTreeSet::new(),
        doubt: None,
        cut_state: None,
        given_up: BTreeSet::new(),
        cut_off: BTreeSet::new(),
        page_deleted: None,
        page_lives_by_save: false,
        life_told: false,
        person_deleted: None,
        store_at_deletion: None,
        not_in_old_base: BTreeSet::new(),
        taken_off_unrecorded: None,
        common: Rows::default(),
        deleted_in: None,
        deleted_beside_write: false,
        slot_beside_deleted: None,
        old_file_in_slot: false,
        saved_at_deletion: 0,
        return_saved: false,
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
        todo_line_gone: false,
        quality: Vec::new(),
    };
    case.world.start();
    let mut seen: Vec<Notice> = Vec::new();
    let at_once = matches!(actions.first(), Some(Action::AtOnce));
    case.know_the_base();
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
        if case.world.new_empty_page {
            assert!(
                !strict || todo.is_empty(),
                "steps behind the end of the case: {todo:?}"
            );
            break;
        }
    }
    if result.is_ok() && !waits_for_join && !case.world.new_empty_page {
        result = case.rest();
        seen.extend(case.notices_at_rest.iter().cloned());
    }
    if result.is_ok() && !waits_for_join && !case.world.new_empty_page {
        result = case.slots_end();
    }
    watch(&case);
    if let (Ok(()), Some(why)) = (&result, case.wrong_notice.take()) {
        result = Err(why);
    }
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
            Want::BeforeHelp(what, has)
                if case.before_help.is_empty() || !case.before_help.iter().all(|n| has(n)) =>
            {
                Err(format!(
                    "not {what} before each help: {:?}",
                    case.before_help
                ))
            }
            Want::BeforeHelp(..) => Ok(()),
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
    let result = result.map_err(|e| {
        let away = case.ledger.old_window.away();
        let notices = case
            .world
            .core
            .as_ref()
            .map(|core| core.notices())
            .unwrap_or_default();
        let unsafe_words = case.ledger.not_safe(
            &case.world.store,
            &super::case::page_id(),
            &case.file_text(),
            &case.world.disk,
            &notices,
            &case.told_copies,
        );
        format!(
            "{e}\n{AWAY}{away:?}\n{NOT_SAFE}{unsafe_words:?}\n{}",
            case.world.last_steps()
        )
    });
    for by in case.ledger.absent_by.values() {
        case.world.counts.add(format!("O1 excused: {by}"));
    }
    let of_ledger = [
        (
            super::oracle::BACK_AFTER_OLD_WINDOW,
            case.ledger.back_after_old_window,
        ),
        (
            super::oracle::PUT_BACK_ELSEWHERE,
            case.ledger.put_back_elsewhere,
        ),
    ];
    for (what, n) in of_ledger.into_iter().filter(|(_, n)| *n > 0) {
        *case.world.counts.0.entry(what.into()).or_default() += n;
    }
    if case.ledger.unreadable_as_opened > 0 {
        case.world.counts.add(super::oracle::UNREADABLE_AS_OPENED);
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
    *all.0.entry(super::oracle::OLD_TYPING.into()).or_default() += case.ledger.old_typing;
    *all.0
        .entry(super::oracle::OWN_WRITE_DELETED.into())
        .or_default() += case.ledger.own_write_deleted;
    *all.0
        .entry(super::oracle::LATE_WORD_BACK.into())
        .or_default() += case.ledger.late_word_back;
    *all.0.entry(super::oracle::ID_TAKEN_OFF.into()).or_default() += case.ledger.id_taken_off;
    if !case.quality.is_empty() {
        QUALITY_STEPS.set(case.world.last_steps());
    }
    result.map(|()| case.quality)
}

thread_local! {
    static PANIC_AT: RefCell<String> = const { RefCell::new(String::new()) };
    /// The steps of the last case of this thread that broke a quality rule.
    static QUALITY_STEPS: RefCell<String> = const { RefCell::new(String::new()) };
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
        Action::CloseCopy { .. } => {
            let mut steps = vec![Action::Open { buffer: 0 }, holon(HolonOp::Edit)];
            steps.extend(saved(TextOp::Edit, SaveHow::InPlace));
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
        "TypedName",
        "OnlyOutline",
    ]
    .into_iter()
    .find(|word| step.contains(word))
}

/// Org, the start with its first steps, no exchange of names, at once, the
/// other steps.
type Drawn = (bool, (Start, Vec<Action>), bool, bool, Vec<Action>);

fn random_case() -> impl Strategy<Value = Drawn> {
    (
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
    )
}

/// A runner stops after so many reds of different kinds.
const MOST_KINDS: usize = 12;

/// What proptest puts before the text of a red.
fn red_of(end: &str) -> &str {
    let red = end
        .strip_prefix("Test failed: org ")
        .unwrap_or_else(|| panic!("no red ended a runner: {end}"));
    red.split_once(": ").expect("a red has its form").1
}

/// The begin of the first line of a red, without its words, ids and numbers.
fn kind_of_red(red: &str) -> String {
    let line = red.lines().next().unwrap_or_default();
    let is_name =
        |word: &str| word.contains(|c: char| c.is_ascii_digit() || c == '"') && !is_rule(word);
    let words = line
        .split(' ')
        .map(|word| if is_name(word) { "#" } else { word });
    let mut words = Vec::from_iter(words);
    words.dedup_by(|a, b| *a == "#" && *b == "#");
    words.truncate(12);
    words.join(" ")
}

/// "O1:" names a rule of the oracle.
fn is_rule(word: &str) -> bool {
    word.starts_with("KEPTTOLD") || word.strip_prefix('O').is_some_and(|n| n.ends_with(':'))
}

/// Before the words and lines of [`super::oracle::WindowTookAway::away`] in a
/// red.
const AWAY: &str = "an old window took away: ";
const OLD_WINDOW: &str =
    "#2082: a save of a window that is older than Holon's last write of the line";
const SAME_TEXT: &str =
    "the notice of a kept copy says that the texts differ, and they are the same";

/// Before what [`super::oracle::Ledger::not_safe`] found at the end of a red.
const NOT_SAFE: &str = "typed words that are not safe: ";

/// A red with one of these stops the gate: a word, a value or an edit is gone
/// or waits, and nobody is told, or the program ends or comes to no rest.
const STOPS: [&str; 17] = [
    "O1: ",
    "O8: ",
    "O2: store and file differ",
    "O2: the ids differ",
    "O2: the file at rest",
    "O2: drawer and top text",
    "panic at ",
    "no rest",
    "the value ",
    "and it is gone",
    "both sides set the keyword",
    "no notice says so",
    "nobody typed it",
    "an older store: the file and the lines",
    "that it lacks is deleted",
    "the rows of a take-in were not taken",
    "nothing to do",
];

/// All other reds are counted by their kind.
fn stops(red: &str) -> bool {
    let first = red.lines().next().unwrap_or_default();
    let of_a_value = first.contains(" alone to ") && !first.starts_with("Text of ");
    STOPS.iter().any(|stop| first.contains(stop)) || first.ends_with("did not arrive") || of_a_value
}

/// Known faults that would stop the gate, by the facts of their cases or by a
/// line that the judge writes from its state. Each has
/// a `known_red` test, and all share [`MOST_RARE`].
pub fn rare_fault(red: &str) -> Option<&'static str> {
    let first = red.lines().next().unwrap_or_default();
    let has = |step: &str| red.contains(step);
    let judged = |what: &str| red.lines().any(|line| line == what);
    if judged(super::oracle::OLDER_SAVED_AGAIN) {
        Some("rare: an older word that an old window saved over a newer one is not told")
    } else if judged(super::rest::MOVE_UNDONE) {
        Some("rare: a move in Holon is undone after a crash with old records")
    } else if judged(super::oracle::OLD_BASE_TOLD_AS_BOTH) {
        Some("rare: after a crash with old records a word is only in a copy that says both stand")
    } else if first.starts_with("the value ") && has("* Crash") && has("op: InsertCut") {
        Some("rare: a crash loses the value of a line that was cut and pasted")
    } else if first.starts_with("a page that Holon deleted is live") && has("* CrashOldRecords") {
        Some("rare: a deleted page is live after a crash with old records")
    } else if first.starts_with("O8: ") && has("op: InsertCut") && has("* DeletePage") {
        Some("rare: two windows and a deleted page leave a word two times")
    } else {
        None
    }
}

/// The most counted cases of all kinds together in 1,000 random cases: about 52
/// were measured, and three standard deviations stand above them. A run above
/// it is a finding.
const MOST_COUNTED: usize = 75;

/// The most cases of all rare faults together in 1,000 random cases: each came
/// up at most once in 1,000.
const MOST_RARE: usize = 4;

/// The counted kinds are red above their one limit, the rare faults above
/// theirs.
fn count_reds(kinds: &BTreeMap<String, usize>, cases: usize) -> Vec<String> {
    let (rare, counted): (Vec<_>, Vec<_>) = kinds
        .iter()
        .partition(|(kind, _)| kind.starts_with("rare: "));
    let sum = |of: &[(&String, &usize)]| of.iter().map(|(_, n)| **n).sum::<usize>();
    let mut red = Vec::new();
    for (what, of, most) in [
        ("counted", counted, MOST_COUNTED),
        ("rare", rare, MOST_RARE),
    ] {
        let (all, most) = (sum(&of), (cases * most).div_ceil(1000));
        println!("COUNTED {all} {what} in {cases} random cases, quality hits too, limit {most}");
        if all > most {
            red.push(format!(
                "RED {all} {what} random cases of {cases}, limit {most}: {of:?}"
            ));
        }
    }
    red
}

#[test]
fn a_red_that_nobody_is_told_stops_and_all_others_have_one_limit() {
    for (red, stop) in [
        ("O1: w1 (Holon) is lost: in store false", true),
        (
            "O8: w4 stands 2 times in the file, and no notice names it: []",
            true,
        ),
        ("an edit in the file did not arrive\nexpected", true),
        (
            "an edit in the file did not arrive, and a notice tells it\nexpected",
            false,
        ),
        (
            "Keyword of block:l1 was changed by Holon alone to None, at rest",
            true,
        ),
        (
            "Text of block:l1 was changed by Holon alone to None, at rest",
            false,
        ),
        (
            "O4: a notice came without its cause\nO1: in a later line",
            false,
        ),
    ] {
        assert_eq!(stops(red), stop, "{red}");
    }
    let page = "a page that Holon deleted is live, and no notice says so: x";
    assert!(rare_fault(page).is_none());
    assert!(rare_fault(&format!("{page}\n* CrashOldRecords {{ commits: 3 }}")).is_some());
    for (line, rare) in [
        (super::oracle::OLDER_SAVED_AGAIN, true),
        (super::rest::MOVE_UNDONE, true),
        (super::oracle::OLD_BASE_TOLD_AS_BOTH, true),
        ("nothing that the judge knows", false),
    ] {
        assert_eq!(rare_fault(&format!("O1: x\n{line}\nsteps")).is_some(), rare);
    }
    let kinds = |a, b, rare| {
        let of = [("a", a), ("b", b), ("rare: c", rare)];
        BTreeMap::from(of.map(|(kind, n)| (kind.to_string(), n)))
    };
    for (kinds, reds) in [
        (kinds(74, 1, 4), 0),
        (kinds(75, 1, 0), 1),
        (kinds(0, 0, 5), 1),
    ] {
        assert_eq!(count_reds(&kinds, 1000).len(), reds, "{kinds:?}");
    }
}

/// A name that the random cases must reach, but that came up in none of the
/// 4,000 green ones measured. A run asks for it from this many cases on: then
/// at least 5 are expected at one in 4,000.
const RARE_DRAWS: [&str; 1] = [super::sides::TWO_KEYS];
const ASKED_FROM: u64 = 5 * 4_000;

/// 1,000 cases in the gate; `PROPTEST_CASES` sets another number for each
/// runner.
fn cases_of_a_runner() -> u32 {
    std::env::var("PROPTEST_CASES").map_or(125, |n| n.parse().expect("a number of cases"))
}

/// What a red says is gone: its words, or the name of its line.
fn gone_in(first: &str) -> Vec<String> {
    let between = |from: &str, to: &str| Some(first.split_once(from)?.1.split_once(to)?.0);
    let words = |text: &str| Vec::from_iter(super::oracle::words_in(text));
    if let Some(lost) = first.strip_prefix("O1: ") {
        lost.split_once(" (")
            .map(|(lost, _)| words(lost))
            .unwrap_or_default()
    } else if first.starts_with("KEPTTOLD1987 side: [") {
        between("side: [", "] of Holon went from ")
            .map(words)
            .unwrap_or_default()
    } else if first.starts_with("the value ") {
        let line = between(
            " of Holon at block:",
            " is not in the store and in no told copy",
        );
        line.map(|line| vec![format!("<<{line}>>")])
            .unwrap_or_default()
    } else if first.starts_with("after a stop in a take-in ") {
        between(" must be (\"", "\", ")
            .map(words)
            .unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// All that the red says is gone went by a save of an old window.
fn by_an_old_window(red: &str) -> bool {
    let gone = gone_in(red.lines().next().unwrap_or_default());
    let away = red
        .lines()
        .find_map(|line| line.strip_prefix(AWAY))
        .unwrap_or_default();
    !gone.is_empty() && gone.iter().all(|gone| away.contains(&format!("{gone:?}")))
}

type WrittenCase = (String, Start, Vec<Action>, Want);

fn written_cases() -> impl Iterator<Item = WrittenCase> {
    super::examples::static_examples()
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
}

/// An old window saves over a synced word of Holon, and the notice of a copy
/// that was made for another line says that both sides stand.
const BOTH_STAND: &str = "the notice says that both stand: ";

/// The newer word of Holon stands; the word that the window had opened does not
/// come back.
const SAVED_AGAIN: &str =
    "Text of block:l1 was changed by the file alone to Some(\"w1\"), at rest it is Some(\"w4\")";
const STAYS_AWAY: &str =
    "an older word that an old window saved again stays away, and nobody is told";

/// Fixed cases that are red until their cards are done: the name, a text that
/// the red has, and the fault. Another red of the same case is a new one.
const KNOWN_RED_CASES: [(&str, &str, &str); 11] = [
    (
        "the write that a start finds open has a word, its line is deleted, and the program saves it again",
        BOTH_STAND,
        OLD_WINDOW,
    ),
    (
        "the same, and an earlier save in another slot brings the line back",
        BOTH_STAND,
        OLD_WINDOW,
    ),
    (
        "the deletion is saved, then a stop, and the program saves the deleted line again",
        BOTH_STAND,
        OLD_WINDOW,
    ),
    (
        "the process ends when the page is off its path, and an old text goes there",
        BOTH_STAND,
        OLD_WINDOW,
    ),
    (
        "a save that the store refuses is deleted with its file, and the deleted page comes back",
        "one kept copy with w6 wanted, there are [",
        "a second kept copy that nobody needs",
    ),
    (
        "a late slot text puts a line below another one, then a save moves it to the top",
        "what: Overruled(Place), question: None",
        "a notice about an older place of a line that the same person moved later",
    ),
    (
        "both sides move one line, and the file moves it to another place",
        "PLACES: the file put ",
        "the place that Holon gave a line wins over the place of the file, and nobody is told",
    ),
    (
        "an old window saves a word that a write of Holon had changed before the file went",
        SAVED_AGAIN,
        STAYS_AWAY,
    ),
    (
        "an old window types a word beside one that a write of Holon had changed before the file went",
        SAVED_AGAIN,
        STAYS_AWAY,
    ),
    (
        "an old window saves again what the older records have, after its page went and came back",
        "O4: a notice came without its cause (failed: {}): Notice { about: Vault, what: TextWaitsInSlot(",
        "a notice about a slot that has no text of its own, after a crash with older records",
    ),
    (
        "Holon moves the line away behind which it put a new one, and the file moved another line",
        "PLACES: Holon put u10 before ",
        "the file moves a line away from the new line that Holon put before it, and nobody is told",
    ),
];

/// The fault of a fixed case whose red is known.
fn known_case(name: &str, red: &str) -> Option<&'static str> {
    let known = KNOWN_RED_CASES.iter().find(|(case, ..)| *case == name);
    known.and_then(|(_, has, fault)| red.contains(has).then_some(*fault))
}

/// Red until each fault is repaired; a green case leaves the list.
#[test]
#[ignore = "known red: Keep a copy when an older window saves over newer words"]
fn known_red_the_fixed_cases_with_a_known_fault() {
    let is_listed = |name: &str| KNOWN_RED_CASES.iter().any(|(case, ..)| *case == name);
    let cases = Vec::from_iter(written_cases().filter(|(name, ..)| is_listed(name)));
    assert_eq!(cases.len(), KNOWN_RED_CASES.len());
    let red = Vec::from_iter(cases.iter().filter_map(|(name, start, steps, want)| {
        let end = run_checked(false, *start, false, steps, *want, true);
        end.err()
            .map(|e| format!("{name}: {:?}: {e}", known_case(name, &e)))
    }));
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}

/// A random red whose cause has a card. Only facts of the red itself name it,
/// so a lost word without them stays red.
fn known_class(red: &str) -> Option<&'static str> {
    let first = red.lines().next().unwrap_or_default();
    let log = red.lines().nth(1).unwrap_or_default();
    let lost = first.starts_with("O1: ");
    let asked = |notice: &str| {
        notice.starts_with("Page(EntityUri(\"block:p1\")), what: NoFile(")
            && notice.contains("question: Some(")
    };
    let old_window = || {
        let since = log.rsplit_once("Gone(OtherEditor)")?.1;
        since.split_once("Back { as_synced: false, unread: true, replaced: false }")
    };
    if lost
        && first.contains(" is lost: in store true, in file false;")
        && first.split("Notice { about: ").any(asked)
    {
        Some("a page waits for the answer about its file, and a new page has its path")
    } else if lost
        && first.contains(" (Holon) is lost: ")
        && old_window().is_some_and(|(_, since)| since == "), (0, Entered)]")
    {
        Some("#2082: an old window saves over a word of a page that Holon brought back")
    } else if by_an_old_window(red) {
        Some(OLD_WINDOW)
    } else if first.starts_with("KEPTTOLD1987 side: ")
        && first.contains(" has the words and the title of ")
        && first.contains("the notice says that they differ: ")
    {
        Some(SAME_TEXT)
    } else {
        None
    }
}

// Examples, not a PBT: each text is of a red that a random run gave.
#[test]
fn a_known_class_needs_the_facts_of_its_cause() {
    let asked = "notices [Notice { about: Page(EntityUri(\"block:p1\")), what: NoFile(GoneWithNews), question: Some(Question { })}]";
    let lost = |side: &str, store: bool, notices: &str, log: &str| {
        format!(
            "O1: w1 ({side}) is lost: in store {store}, in file false; {notices}\n    its log [{log}]"
        )
    };
    let back = "(43, Gone(OtherEditor)), (43, TakenBy(2, {\"w10\"}, false)), (0, Deleted), (0, Back { as_synced: false, unread: true, replaced: false }), (0, Entered)";
    for (red, known) in [
        (lost("Holon", true, asked, ""), true),
        (lost("Holon", true, "notices []", ""), false),
        (lost("Holon", false, asked, ""), false),
        (lost("Holon", false, "notices []", back), true),
        (lost("Editor", false, "notices []", back), false),
        (
            lost(
                "Holon",
                false,
                "notices []",
                &format!("{back}, (44, Entered)"),
            ),
            false,
        ),
        (lost("Holon", false, "notices []", "(0, Entered)"), false),
    ] {
        assert_eq!(known_class(&red).is_some(), known, "{red}");
    }
    let value = "the value String(\"w25~more\") of Holon at block:l1 is not in the store and in no told copy or its list: []";
    let stop = "after a stop in a take-in block:l1 must be (\"w9\", None), at rest it is Some((\"w1\", None))";
    let both = "KEPTTOLD1987 side: [\"w8\", \"w9\"] of Holon went from block:p1, and the notice says that both stand: []";
    let other =
        "O1: w9 (Editor) is lost: in store false, in file false; notices []\n    its log []";
    for (red, needs) in [
        (value, "<<l1>>"),
        (stop, "w9"),
        (both, "w8 w9"),
        (other, "w9"),
    ] {
        let needs = Vec::from_iter(needs.split(' '));
        let class = |away: &[&str]| known_class(&format!("{red}\n{AWAY}{away:?}\n  steps"));
        assert_eq!(class(&needs), Some(OLD_WINDOW), "{red}");
        assert_eq!(class(&needs[1..]), None, "{red}");
        assert_eq!(class(&["w1", "w99"]), None, "{red}");
    }
    assert_eq!(known_class(&format!("O9: \"w9\"\n{AWAY}[\"w9\"]")), None);
}

// Examples, not a PBT: the kinds are read off texts that the oracle wrote.
#[test]
fn a_red_is_known_only_by_its_rule_and_not_by_its_words() {
    let lost = "O1: w1 (Editor) is lost: in store false, in file true; typed over it";
    let end = format!("Test failed: org false: {lost}.\nminimal failing input: 1");
    assert!(red_of(&end).starts_with(lost));
    for (other, same) in [
        (
            "O1: w27 (Editor) is lost: in store false, in file true; typed over it",
            true,
        ),
        (
            "O1: w1 w2 (Editor) is lost: in store false, in file true; typed over it",
            true,
        ),
        (
            "O1: w1 (Holon) is lost: in store false, in file true; typed over it",
            false,
        ),
        (
            "O1: w1 (Editor) is lost: in store false, in file false; typed over it",
            false,
        ),
        (
            "O9: the last save of block:l2 typed {\"w8\"}, at rest",
            false,
        ),
    ] {
        assert_eq!(kind_of_red(lost) == kind_of_red(other), same, "{other}");
    }
}

fn random_config(seed: u64, runner_at: usize) -> Config {
    Config {
        failure_persistence: None,
        max_shrink_iters: 300,
        rng_seed: RngSeed::Fixed(seed + runner_at as u64),
        ..Config::default()
    }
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

    /// The steps that found nothing to do more often than something, by more
    /// than two standard deviations of an even draw, or that never did a thing
    /// in four draws.
    fn mostly_nothing(&self) -> Vec<String> {
        let steps = self
            .sums
            .iter()
            .filter_map(|(what, (_, nothing))| Some((what.strip_prefix(NOTHING)?, *nothing)));
        steps
            .map(|(what, nothing)| (what, self.times(what), nothing))
            .filter(|(_, did, nothing)| {
                let never = *did == 0 && *nothing >= 4;
                never || nothing > did && (nothing - did).pow(2) > 4 * (nothing + did)
            })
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
        (nothing("never"), 4),
        ("zero".into(), 0),
        ("holon Edit".into(), 2),
    ];
    counts.add(&BTreeMap::from(first), "outline");
    let second = [
        (nothing("half"), 1),
        ("less".into(), 1),
        ("by chance".into(), 6),
        (nothing("by chance"), 8),
        (nothing("holon Edit"), 5),
    ];
    counts.add(&BTreeMap::from(second), "org");
    counts.add(&BTreeMap::from([(nothing("less"), 8)]), "org");
    assert_eq!(counts.cases, 3);
    assert_eq!(counts.sums["half"], (1, 2));
    assert_eq!(counts.sums[&nothing("half")], (2, 2));
    assert!(!counts.sums.contains_key("zero"));
    let told = [
        "holon Edit, org: did 0, nothing to do 5",
        "less: did 1, nothing to do 8",
        "never: did 0, nothing to do 4",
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
    let mut examples = Vec::from_iter(written_cases());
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
    let kinds: Mutex<BTreeMap<String, usize>> = Mutex::default();
    // Per word of `not_in_org`, beside the number of the steps that stayed.
    let org_steps: Mutex<BTreeMap<&str, u64>> = Mutex::default();
    let begin = Instant::now();
    let random = |runner_at: usize| {
        let mut runner = TestRunner::new(Config {
            cases: cases_of_a_runner(),
            ..random_config(seed, runner_at)
        });
        let failed = Cell::new(false);
        let mut reds: Vec<String> = Vec::new();
        let known = RefCell::new(BTreeMap::<String, usize>::new());
        // The runner goes on behind its last red, with the cases that are left.
        while reds.len() < MOST_KINDS {
            failed.set(false);
            let end = runner.run(
                &random_case(),
                |(org, (start, first), no_swap, at_once, actions)| {
                    let at_once = at_once.then_some(Action::AtOnce).into_iter().collect();
                    let mut steps = [at_once, first, actions].concat();
                    for step in steps.iter().filter(|_| org && !failed.get()) {
                        let word = not_in_org(step).unwrap_or("stays");
                        *org_steps.lock().unwrap().entry(word).or_default() += 1;
                    }
                    steps.retain(|step| if org { fits_org(step) } else { !only_org(step) });
                    // A red of a known kind ends no run and takes no part in
                    // making a red of another kind smaller.
                    // Each one is told with its steps.
                    let is_known = |red: &str| {
                        let mut known = known.borrow_mut();
                        let Some(times) = known.get_mut(&kind_of_red(red)) else {
                            return false;
                        };
                        if !failed.get() {
                            *times += 1;
                            println!("random runner {runner_at}, one more, org {org}: {red}");
                        }
                        true
                    };
                    let red = |e: String| {
                        let kind = known_class(&e).or_else(|| rare_fault(&e)).map(String::from);
                        if let Some(kind) = kind.or_else(|| (!stops(&e)).then(|| kind_of_red(&e))) {
                            if !failed.get() {
                                println!(
                                    "random runner {runner_at}, counted {kind}, org {org}: {e}"
                                );
                                *kinds.lock().unwrap().entry(kind).or_default() += 1;
                            }
                            return Ok(());
                        }
                        if is_known(&e) {
                            return Ok(());
                        }
                        failed.set(true);
                        Err(TestCaseError::fail(format!("org {org}: {e}")))
                    };
                    let found = match run_drawn(org, start, no_swap, &steps) {
                        Ok(found) => found,
                        Err(e) => return red(e),
                    };
                    // The runner makes a red case smaller; those runs do not
                    // count.
                    if failed.get() {
                        return Ok(());
                    }
                    let form = if org { "org" } else { "outline" };
                    LAST_COUNTS.with_borrow(|case| random_counts.lock().unwrap().add(case, form));
                    if let Some((_, why)) = found.iter().find(|(q, _)| Some(*q) == strict_rule) {
                        return red(why.clone());
                    }
                    let text = format!("org {org}, {start:?}, no_swap {no_swap}: {steps:?}");
                    quality::count(&mut tally.lock().unwrap(), &found, steps.len(), &text);
                    Ok(())
                },
            );
            let Err(e) = end else { break };
            let e = e.to_string();
            known.borrow_mut().insert(kind_of_red(red_of(&e)), 0);
            // Told at once: a run that its time limit stops tells no list.
            println!(
                "random runner {runner_at}, {:.0} s: {e}",
                begin.elapsed().as_secs_f64()
            );
            reds.push(format!("random cases: {e}"));
        }
        for (kind, more) in known.into_inner() {
            println!("random runner {runner_at}: {more} more red cases of \"{kind}\"");
        }
        reds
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
    let randoms: Vec<OnceLock<Vec<String>>> = (0..RUNNERS).map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    // The excuses, each with its fixed case of the fewest steps.
    let least_cases: Mutex<BTreeMap<String, (usize, String)>> = Mutex::default();
    let (static_end, random_begin) = (Mutex::new(Duration::ZERO), OnceLock::new());
    let work = || {
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if let Some(((name, start, steps, want), no_swap, org)) = pieces.get(at) {
                let result =
                    run_checked(*org, *start, *no_swap, steps, *want, true).and_then(|found| {
                        let steps = QUALITY_STEPS.take();
                        quality::check_named(name, *org, *no_swap, &found)
                            .map_err(|e| format!("{e}\n{steps}"))
                    });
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
    for (((example, ..), no_swap, org), result) in pieces.iter().zip(statics) {
        let name = format!(
            "static example \"{example}\", no_swap {no_swap}{}",
            if *org { ", org" } else { "" }
        );
        match result.into_inner().unwrap() {
            Ok(()) => println!("GREEN {name}"),
            Err(e) => match known_case(example, &e) {
                Some(fault) => println!("KNOWN RED {name}: {fault}"),
                None => red.push(format!("RED {name}: {e}")),
            },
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
            .flat_map(|result| result.into_inner().unwrap()),
    );
    let cases = RUNNERS * cases_of_a_runner() as usize;
    let mut kinds = kinds.into_inner().unwrap();
    let tally = tally.into_inner().unwrap();
    let lines = quality::report(&tally, cases);
    for (rule, found) in &tally {
        kinds.insert(format!("QUALITY {rule:?}"), found.cases.len());
    }
    for line in lines {
        println!("{line}");
    }
    for (kind, times) in &kinds {
        println!("COUNTED {times} of kind \"{kind}\"");
    }
    red.extend(count_reds(&kinds, cases));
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
    let green = random_counts.cases as usize;
    let of = |is: &dyn Fn(&str) -> bool| {
        let of = kinds.iter().filter(|(kind, _)| is(kind));
        of.map(|(_, n)| n).sum::<usize>()
    };
    let quality = of(&|kind| kind.starts_with("QUALITY "));
    let rare = of(&|kind| kind.starts_with("rare: "));
    let counted = of(&|_| true) - quality - rare;
    println!(
        "random cases: {cases} = {green} green + {counted} with a counted reason + {rare} rare + {} red or not run",
        cases - green - counted - rare
    );
    println!("random cases that are green: {green}, quality hits in them: {quality}");
    // A run of the fixed cases has one random case for each runner, and one of
    // 1,000 cases with fewer green ones is red already.
    let full = random_counts.cases >= 900;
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
        super::page_deleted::READ_AFTER_ROW,
        super::page_deleted::NOTHING_NAMES_IT,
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
        super::rest::BACK_WITHOUT_BASE,
        super::rest::SIDES_WITHOUT_RECORDS,
        super::came::ANSWER_WITHOUT_ID,
        super::came::PAGE_IS_BACK,
        super::came::QUESTION_ENDED,
        super::case::OVER_BEFORE_ID,
        super::case::BACK_AS_WITHOUT_FILE,
        super::case::RETYPED,
        super::page_deleted::BOTH_DELETED,
        super::page_deleted::BACK_UNSEEN,
        super::page_deleted::SIGHT_LOST,
        super::page_deleted::TYPED_OVER_UNREAD,
        super::page_deleted::LINE_GOES_WITH_FILE,
        super::page_deleted::ANSWERED_TEXT_GOES,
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
        super::driver::NEW_EMPTY_PAGE,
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
        super::in_doubt::LANDED,
        places::GONE_WITHOUT_FILE,
        super::excused::COPY_AT_A_START,
        "stop without an old text",
        "stop before the first take-in, without an old text",
        "stop before the first listing, no file yet",
        "a moved line without an id stands two times",
        super::rest::CHANGED_TWICE,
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
        super::case::ONLY_TAKES_OUT,
        super::case::BACK_BY_HOLON,
        super::rest::QUESTION_OUTLIVES_NEWS,
        super::rest::OLDER_BASE_BRINGS_BACK,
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
        super::rest::OLD_WINDOW_NAMED,
        super::rest::WENT_WITH_UNSHOWN,
        super::rest::TYPED_OVER_IN_A_NEW_LINE,
        super::ends::BACK_BESIDE_NEW_LINE,
        super::rest::NO_TITLE_LINE,
        super::rest::HIDDEN_NOT_BACK,
        super::rest::HIDDEN_NOT_BACK_PAGE,
        super::rest::NOTED_BEFORE,
        super::rest::NOTED_THEN_DELETED,
        super::rest::NOTED_THEN_DELETED_AGAIN,
        super::rest::TOLD_THEN_DELETED,
        super::rest::VALUE_IN_CLOSED,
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
        super::sides::WAITED_FOR_A_FILE,
        super::rest::ANSWERS_WAIT,
        super::rest::IN_A_NEW_LINE,
        super::case::BARE_CHANGED_BY_BOTH,
        super::case::CHANGED_BESIDE_ITS_ID,
        super::case::NEW_LINE_OF_TWO_LENGTHS,
        super::case::NEW_LINE_BELOW_A_DELETED,
        super::case::COPY_TAKES_THE_ID,
        super::oracle::OLD_TYPING,
        super::oracle::OLD_WINDOW,
        super::oracle::OWN_WRITE_DELETED,
        super::oracle::LATE_WORD_BACK,
        super::oracle::ID_TAKEN_OFF,
        super::oracle::PUT_BACK_ELSEWHERE,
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
        super::case::PUT_BACK_UNSEEN,
        super::case::TEXT_OF_OLDER_RECORD,
        super::notices::ASKED_TEXT_IN_HALF,
        super::notices::QUESTION_AGAIN,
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
            let rare = RARE_DRAWS.contains(&what.as_str()) && random_counts.cases < ASKED_FROM;
            if !rare || counts.get(&what) == 0 {
                never.push(what);
            }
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

/// The rule that a red message names, with a placeholder for each id, word and
/// number, and without the contents of lists. A name in it has a digit.
pub fn cause_key(red: &str) -> String {
    let mut rest = red.lines().next().expect("a red has a message");
    let mut key = String::new();
    let mut quoted = false;
    while let Some(c) = rest.chars().next() {
        let is_name = |c: char| c.is_alphanumeric() || "-_./:".contains(c);
        let name = &rest[..rest.find(|c| !is_name(c)).unwrap_or(rest.len())];
        let name = name.trim_end_matches([':', '.']);
        if !name.is_empty() {
            rest = &rest[name.len()..];
            let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
            let shown = if let Some((file, _)) = name.split_once(".rs:") {
                format!("{file}.rs")
            } else if !name.contains(|c: char| c.is_ascii_digit())
                || key.is_empty() && name.strip_prefix('O').is_some_and(digits)
            {
                name.to_string()
            } else if name.strip_prefix('w').is_some_and(digits) {
                "<word>".into()
            } else if name.starts_with(|c: char| c.is_ascii_digit()) {
                "<n>".into()
            } else {
                "<id>".into()
            };
            // A text of several words is one.
            if shown.starts_with('<') && key.ends_with(&format!("{shown} ")) {
                key.pop();
            } else {
                key += &shown;
            }
            continue;
        }
        // The braces of a struct follow its name; a set has none.
        let before = key.trim_end().rsplit(|c: char| !c.is_alphanumeric()).next();
        let of_a_set = c == '{' && !before.unwrap().starts_with(char::is_uppercase);
        if !quoted && (c == '[' || of_a_set) {
            key += if c == '[' { "[..]" } else { "{..}" };
            rest = &rest[end_of_list(rest)..];
            continue;
        }
        if c == '\\' {
            let escaped = rest.chars().take(2).map(char::len_utf8).sum();
            key += &rest[..escaped];
            rest = &rest[escaped..];
            continue;
        }
        quoted ^= c == '"';
        key.push(c);
        rest = &rest[c.len_utf8()..];
    }
    key
}

/// Behind the bracket that closes the first one; a cut text ends open.
pub fn end_of_list(text: &str) -> usize {
    let (mut open, mut quoted, mut escaped) = (0, false, false);
    for (at, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '[' | '{' if !quoted => open += 1,
            ']' | '}' if !quoted => {
                open -= 1;
                if open == 0 {
                    return at + 1;
                }
            }
            _ => {}
        }
    }
    text.len()
}

fn can_be_a_loss(key: &str) -> bool {
    key.starts_with("O1:")
        || key.starts_with("O9:")
        || [
            "did not arrive",
            "is lost",
            "no kept copy",
            "it is gone",
            "was changed by",
        ]
        .iter()
        .any(|part| key.contains(part))
}

/// Messages of the judge, each of another rule or with another notice.
const REDS: [fn(u32, bool) -> String; 9] = [
    |n, _| {
        format!(
            "O9: w{n} of an old buffer, typed in block:l{n} that Holon changed, is in no kept copy: [Notice {{ about: File(FileKey(\"page.kept-ae0{n}.outline\")) }}]"
        )
    },
    |n, more| {
        let gone = if more { "w3, w4" } else { "" };
        format!(
            "O1: w{n} (Holon) is lost: in store false, in file false; typed over it and gone {{{gone}}}; notices []"
        )
    },
    |n, _| {
        format!(
            "O1: w{n} (Editor) is lost: in store false, in file false; typed over it and gone {{}}; notices []"
        )
    },
    |_, _| "an edit in the file did not arrive".into(),
    |n, more| {
        let failed = if more {
            "\"the look at the slot failed\""
        } else {
            ""
        };
        format!(
            "O4: a notice came without its cause (failed: {{{failed}}}): Notice {{ about: Vault, what: TextWaitsInSlot(SlotName(\".holon/slots/s{n}\")), question: None }}"
        )
    },
    |n, _| {
        format!(
            "O4: a notice came without its cause (failed: {{}}): Notice {{ about: Line(EntityUri(\"block:l{n}\")), what: PutBack, question: None }}"
        )
    },
    |n, more| {
        let more = if more { " l7 line-0a" } else { "" };
        format!(
            "PLACES: Holon put line-bf{n} before u{n}, and at rest the row below p1 is [l1 u{n}{more}]"
        )
    },
    |n, more| {
        let text = if more { "w5 w6" } else { "w5" };
        format!(
            "Text of block:line-1d{n} was changed by the file alone to Some(\"{text}\"), at rest it is Some(\"w{n}\")"
        )
    },
    |n, _| {
        format!(
            "panic at crates/holon-file-sync/tests/world/driver.rs:{n}:9: no rest after {n} steps, because of Some(\"TakeIn of page.outline runs\"); notices Some([])"
        )
    },
];

proptest! {
    /// Assures that the harvest puts two reds into one group only when they
    /// break the same rule, whatever ids, words, counts and lists they name.
    #[test]
    fn a_cause_key_is_the_rule_without_its_names(
        (a, n, more) in (0..REDS.len(), 0..5000_u32, any::<bool>()),
        (b, m, longer) in (0..REDS.len(), 0..5000_u32, any::<bool>()),
    ) {
        let first = cause_key(&format!("{}\n0ns Due", REDS[a](n, more)));
        let same = cause_key(&format!("{}\n1s Due", REDS[a](m, longer)));
        let other = cause_key(&REDS[b](m, longer));
        prop_assert_eq!(&first, &same);
        prop_assert_eq!(first == other, a == b, "{} and {}", first, other);
    }
}

/// The judgement of the property about one drawn case, and its steps.
fn harvest_one((org, (start, first), no_swap, at_once, actions): Drawn) -> (usize, Option<String>) {
    let at_once = at_once.then_some(Action::AtOnce).into_iter().collect();
    let mut steps = [at_once, first, actions].concat();
    steps.retain(|step| if org { fits_org(step) } else { !only_org(step) });
    (steps.len(), run_drawn(org, start, no_swap, &steps).err())
}

/// The red cases of one cause.
struct Cause {
    count: usize,
    /// The steps, the runner and the number of the smallest case.
    least: (usize, usize, usize),
}

/// The property stops each of its runners at the first red. This goes on, so
/// one run shows every cause that its cases have: the same cases for the same
/// `RANDOM_SEED` and `PROPTEST_CASES`.
#[test]
#[ignore = "a measurement: it collects the causes of all red random cases"]
fn harvest_of_all_causes() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|info| {
        PANIC_AT.set(info.location().map(ToString::to_string).unwrap_or_default());
    }));
    let seed = random_seed();
    let cases = RUNNERS * Config::default().cases as usize;
    println!("SEEDS {seed} to {}", seed + RUNNERS as u64 - 1);
    let causes: Mutex<BTreeMap<String, Cause>> = Mutex::default();
    let in_threads = |jobs: usize, job: &(dyn Fn(usize) + Sync)| {
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                scope.spawn(|| {
                    loop {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        if at >= jobs {
                            return;
                        }
                        job(at);
                    }
                });
            }
        });
    };
    let begin = Instant::now();
    in_threads(RUNNERS, &|runner_at| {
        let nth = Cell::new(0);
        TestRunner::new(random_config(seed, runner_at))
            .run(&random_case(), |drawn| {
                let this = nth.replace(nth.get() + 1);
                if let (steps, Some(red)) = harvest_one(drawn) {
                    let mut causes = causes.lock().unwrap();
                    let least = (steps, runner_at, this);
                    let cause = causes
                        .entry(cause_key(&red))
                        .or_insert(Cause { count: 0, least });
                    cause.count += 1;
                    cause.least = cause.least.min(least);
                }
                Ok(())
            })
            .unwrap();
    });
    let drawn_time = begin.elapsed();
    let mut causes: Vec<_> = causes.into_inner().unwrap().into_iter().collect();
    causes.sort_by_key(|(key, cause)| (!can_be_a_loss(key), std::cmp::Reverse(cause.count)));
    let red: usize = causes.iter().map(|(_, cause)| cause.count).sum();
    let table = || {
        println!("HARVEST | group | loss | cases | steps of the smallest | cause");
        for (at, (key, Cause { count, least })) in causes.iter().enumerate() {
            let loss = if can_be_a_loss(key) { "loss" } else { "-" };
            println!(
                "HARVEST | {} | {loss} | {count} | {} | {key}",
                at + 1,
                least.0
            );
        }
        println!(
            "HARVEST {cases} drawn cases, {red} red, {} causes, {:.1} causes per 1000 cases",
            causes.len(),
            causes.len() as f64 * 1000.0 / cases as f64
        );
    };
    // Also before the slow part, for a run that its time limit stops.
    table();
    let smaller: Vec<OnceLock<String>> = causes.iter().map(|_| OnceLock::new()).collect();
    in_threads(causes.len(), &|at| {
        let (key, cause) = &causes[at];
        let (_, runner_at, wanted) = cause.least;
        let nth = Cell::new(0);
        let end = TestRunner::new(Config {
            cases: wanted as u32 + 1,
            max_shrink_time: 20_000,
            ..random_config(seed, runner_at)
        })
        .run(&random_case(), |drawn| {
            // The runner draws the cases before the wanted one again.
            if nth.replace(nth.get() + 1) < wanted {
                return Ok(());
            }
            let org = drawn.0;
            match harvest_one(drawn).1 {
                Some(red) if cause_key(&red) == *key => {
                    Err(TestCaseError::fail(format!("org {org}: {red}")))
                }
                _ => Ok(()),
            }
        });
        let shown = match end {
            Err(e) => format!("random cases: {e}"),
            Ok(()) => "NOT RED AGAIN: the same case ended in another way".into(),
        };
        smaller[at].set(shown).unwrap();
    });
    std::panic::set_hook(hook);
    for (at, ((key, _), shown)) in causes.iter().zip(smaller).enumerate() {
        println!("HARVEST GROUP {}: {key}", at + 1);
        println!("{}\n", shown.into_inner().unwrap());
    }
    table();
    println!(
        "HARVEST {:.1} s for the drawn cases, {:.1} s with the smaller ones, {THREADS} threads",
        drawn_time.as_secs_f64(),
        begin.elapsed().as_secs_f64()
    );
    assert!(red == 0, "{red} red cases of {} causes", causes.len());
}
