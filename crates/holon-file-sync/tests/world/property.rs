//! The property of the core on one page and one file: whatever both sides
//! type, no word is lost in silence, and at rest both sides agree.

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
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
use super::format::LineMerge;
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
use super::quality;
use super::quality::Found;
use super::sides::Sides;
use super::store::SimStore;

static OUTLINE: OutlineFormat = OutlineFormat;
static ORG: OrgFormat = OrgFormat;

fn format() -> &'static dyn Format {
    if is_org() { &ORG } else { &OUTLINE }
}
static MERGE: LineMerge = LineMerge;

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
        2 => Just(HolonOp::AddAfter),
        1 => Just(HolonOp::AddChild),
        1 => Just(HolonOp::Delete),
        1 => Just(HolonOp::BringBack),
        1 => Just(HolonOp::Move),
        1 => Just(HolonOp::MoveUnder),
        1 => Just(HolonOp::SetShown),
        1 => Just(HolonOp::SetHidden),
        1 => Just(HolonOp::EditBold),
        1 => Just(HolonOp::BoldWord),
        1 => Just(HolonOp::SetTask),
        1 => Just(HolonOp::SetPart),
        1 => Just(HolonOp::SetUnseen),
        1 => Just(HolonOp::EditBad),
        1 => Just(HolonOp::Title),
    ];
    let text_op = prop_oneof![
        4 => Just(TextOp::Edit),
        3 => Just(TextOp::Add),
        1 => Just(TextOp::AddChild),
        1 => Just(TextOp::Delete),
        1 => Just(TextOp::Unwrap),
        1 => Just(TextOp::MoveUnder),
        1 => Just(TextOp::StripId),
        1 => Just(TextOp::Paste),
        1 => Just(TextOp::PasteMore),
        2 => Just(TextOp::Append),
        1 => Just(TextOp::Retype),
        1 => Just(TextOp::Garble),
        1 => Just(TextOp::EditBold),
        1 => Just(TextOp::SetTask),
        1 => Just(TextOp::TypedName),
        1 => Just(TextOp::Title),
        2 => Just(TextOp::SetShown),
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
        6 => (0..4usize, prop::bool::weighted(0.1))
            .prop_map(|(at, double)| Action::Deliver { at, double }),
        1 => (0..4usize).prop_map(|at| Action::Lose { at }),
        1 => Just(Action::WatchLost),
        10 => (0..4usize, fault()).prop_map(|(at, fault)| Action::Release { at, fault }),
        3 => (kind(), real_fault()).prop_map(|(kind, fault)| Action::ReleaseKind { kind, fault }),
        2 => (0..4usize).prop_map(|at| Action::EndLate { at }),
        1 => (0..4usize, 0..5usize, prop::bool::weighted(0.3), prop::bool::weighted(0.2))
            .prop_map(|(at, pick, agent, old)| Action::Answer { at, pick, agent, old }),
        1 => (0..4usize).prop_map(|at| Action::Close { at }),
        2 => kind().prop_map(Action::RunUntil),
        1 => back.prop_map(|back| Action::Crash { back }),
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

/// A start, and for some cases the steps to a call of a kind that rarely comes
/// up, with its fault.
fn first_steps() -> impl Strategy<Value = (Start, Vec<Action>)> {
    prop_oneof![
        12 => start().prop_map(|start| (start, Vec::new())),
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
    ]
}

/// `RANDOM_SEED=<number>` gives the cases of that seed again, `RANDOM_SEED=new`
/// new ones; without it the seeds are fixed.
fn random_seed() -> u64 {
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

fn last_count(what: &str) -> u64 {
    LAST_COUNTS.with_borrow(|c| c.get(what).copied().unwrap_or(0))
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
        depth,
        text: text.into(),
        shown: None,
        id: id.map(Into::into),
    };
    write_outline(&Outline {
        page: Some("p1".into()),
        title: Some("page".into()),
        lines: lines.iter().map(line).collect(),
    })
}

/// The vault and store before the first start, with two typed lines.
fn first_state(start: Start, ledger: &mut Ledger) -> (SimDisk, SimStore) {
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
fn first_record(start: Start, disk: &SimDisk, store: &SimStore) -> Option<FileRecord> {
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
        store: version,
        format,
        being_taken_in: taken_in,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        waits: Vec::new(),
        owes,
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
    use_org(org);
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
        dropped: BTreeSet::new(),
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
        marked_lines: BTreeSet::new(),
        overs: Default::default(),
        over_shown: BTreeMap::new(),
        deleted_over: BTreeSet::new(),
        shown_texts: String::new(),
        sides: Sides::default(),
        last_saves: LastSaves::default(),
        back_unshown: BTreeSet::new(),
        page_saves: Vec::new(),
        before_half: Default::default(),
        back_in_half: Default::default(),
        emptied: Default::default(),
        own_file_due: false,
        older_only: BTreeMap::new(),
        older_values: BTreeMap::new(),
        older_extra: BTreeMap::new(),
        doubt: None,
        cut_state: None,
        given_up: BTreeSet::new(),
        deleted_in: None,
        quiet,
        notes_lost: start == Start::NotesLost,
        copy_allowed: None,
        copy_needed: BTreeSet::new(),
        deleted_bare: BTreeSet::new(),
        title_copies: BTreeSet::new(),
        no_old_text: None,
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
    for action in actions {
        if result.is_err() {
            break;
        }
        let name = format!("{action:?}");
        let name = name.split([' ', '(', '{']).next().unwrap();
        if case.act(action) {
            case.world.counts.add(format!("action {name}"));
            match action {
                Action::Holon { op, .. } => case.world.counts.add(format!("holon {op:?}")),
                Action::Type { op, .. } => case.world.counts.add(format!("type {op:?}")),
                Action::Save { how, .. } => case.world.counts.add(format!("save {how:?}")),
                _ => {}
            }
        } else if strict {
            result = Err(format!("the step {action:?} found nothing to do"));
            break;
        }
        if matches!(action, Action::Rest) {
            result = case.rest();
            seen.extend(case.notices_at_rest.iter().cloned());
        }
    }
    if result.is_ok() {
        result = case.rest();
        seen.extend(case.notices_at_rest.iter().cloned());
    }
    if result.is_ok() {
        result = case.slots_end();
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
            Want::Has(..) | Want::Lacks(..) | Want::Ends(..) | Want::Stays(..) => Ok(()),
        };
    }
    let result = result.map_err(|e| format!("{e}\n{}", case.world.last_steps()));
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
    result.map(|()| case.quality)
}

thread_local! {
    static PANIC_AT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The step is an edit that only org has.
fn only_org(step: &Action) -> bool {
    let step = format!("{step:?}");
    ["BoldWord", "DESCRIPTION", "OnlyOrg"]
        .iter()
        .any(|word| step.contains(word))
}

/// The step has no outline text, mark or keyword of its own, and it puts no id
/// two times into a file: the org reader refuses such a file as a whole
///.
fn fits_org(step: &Action) -> bool {
    let step = format!("{step:?}");
    ![
        "Text {",
        "PartEnds",
        "PartBytes",
        "Paste",
        "EditBold",
        "SetTask",
        "TypedName",
        "OnlyOutline",
    ]
    .iter()
    .any(|word| step.contains(word))
}

/// [`run_case`]; a panic is a red with its place.
fn run_checked(
    org: bool,
    start: Start,
    no_swap: bool,
    actions: &[Action],
    want: Want,
    strict: bool,
) -> Result<Vec<Found>, String> {
    let run = || run_case(org, start, no_swap, actions, want, strict);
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
        .map(|(name, start, steps, want)| (name.to_string(), start, steps, want))
        .chain(super::fault_cases::stops_at_each_byte())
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
    let random = |runner_at: usize| {
        let mut runner = TestRunner::new(Config {
            failure_persistence: None,
            max_shrink_iters: 300,
            rng_seed: RngSeed::Fixed(seed + runner_at as u64),
            ..Config::default()
        });
        runner
            .run(
                &(
                    prop::bool::weighted(0.33),
                    first_steps(),
                    prop::bool::weighted(0.2),
                    prop::bool::weighted(0.33),
                    prop::collection::vec(action(), 1..60),
                ),
                |(org, (start, first), no_swap, at_once, actions)| {
                    let at_once = at_once.then_some(Action::AtOnce).into_iter().collect();
                    let mut steps = [at_once, first, actions].concat();
                    steps.retain(|step| if org { fits_org(step) } else { !only_org(step) });
                    let found = run_checked(org, start, no_swap, &steps, Want::Nothing, false)
                        .map_err(|e| TestCaseError::fail(format!("org {org}: {e}")))?;
                    if let Some((_, red)) = found.iter().find(|(q, _)| Some(*q) == strict_rule) {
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
    let randoms: Vec<OnceLock<Option<String>>> = (0..RUNNERS).map(|_| OnceLock::new()).collect();
    let next = AtomicUsize::new(0);
    let begin = Instant::now();
    let (static_end, random_begin) = (Mutex::new(Duration::ZERO), OnceLock::new());
    let work = || {
        loop {
            let at = next.fetch_add(1, Ordering::Relaxed);
            if let Some(((name, start, steps, want), no_swap, org)) = pieces.get(at) {
                let result = run_checked(*org, *start, *no_swap, steps, *want, true)
                    .and_then(|found| quality::check_named(name, *org, &found));
                statics[at].set(result).unwrap();
                let mut end = static_end.lock().unwrap();
                *end = begin.elapsed().max(*end);
            } else if let Some(result) = randoms.get(at - pieces.len()) {
                random_begin.get_or_init(|| begin.elapsed());
                result.set(random(at - pieces.len())).unwrap();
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
        pieces.len(),
        static_end.into_inner().unwrap().as_secs_f64(),
        random_time.as_secs_f64()
    );
    std::panic::set_hook(hook);
    let counts = COUNTS.lock().unwrap().take().unwrap_or_default();
    println!("counted ends: {:#?}", counts.0);
    let mut never: Vec<String> = [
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
        "a refusal of a file that never named its page to the core",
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
        "a word that Holon brought back is in no saved store",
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
        "a refusal of a file that no saved record links to its page",
        "a save over a page that the first half of another save emptied",
        super::rest::UNDONE_WORD,
        super::rest::OLDER_VALUE,
        super::rest::TYPED_THEN_HOLON,
        super::rest::BARE_OVER,
        super::ends::BACK_BESIDE_NEW_LINE,
        super::rest::NO_TITLE_LINE,
        super::rest::ANOTHER_BEFORE,
        super::rest::NOTED_BEFORE,
        super::rest::NOTED_THEN_DELETED,
        super::rest::BESIDE_REFUSED,
        super::unknown_end::PASTED_ABOVE_UNKNOWN,
        super::case::UNREAD_LINE_TYPED_OVER,
        super::case::ONLY_THE_RECORD_HAS_IT,
        super::rest::TYPED_WORD_LAST,
        super::rest::WORD_SAVED_AGAIN,
        super::rest::SAVED_AGAIN_OVER_IN_STEP,
        super::rest::SYNCED_WORD_LOST,
        super::sides::SHOWN_SYNCED_OVER_SLOT,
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
        "a save over a write that landed and whose end is not known",
        "a save over a word of a recorded write, beside a write without a record",
        super::notices::OLDER_LINE_BESIDE_WHOLE,
        super::notices::CUT_OFF_GIVEN_UP,
        super::notices::UNWRITABLE_IN_HELP,
        "a buffer that read a cut page is saved into a slot",
        "a text that an answer put aside is saved again before the end of its job",
        "a text that an answer put aside has only words of the last sync",
        "a typed word of a text that an answer put aside is kept",
        "the old text of a slot comes back in the page, the older save in the slot stands",
        "a value that the file does not show, set after the save, is in no copy",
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
    .filter(|what| counts.get(what) == 0)
    .collect();
    never.sort();
    if !never.is_empty() {
        red.push(format!(
            "never came up, so the run tested nothing there: {never:?}"
        ));
    }
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n\n"));
}
