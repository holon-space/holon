//! A start of Holon joins the owner's copy with this device's own store, on
//! files. Drawn: what the person types before each start, and where that start
//! stops or meets an error.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::EntityUri;
use holon_api::SystemClock;
use holon_loro::DocScope;
use holon_loro::LoroDocumentStore;
use holon_loro::join_at_start::AtStart;
use holon_loro::join_at_start::FILES_UNREAD;
use holon_loro::join_at_start::Step;
use holon_loro::join_at_start::finish_ready_join;
use holon_loro::loro_backend::LoroBackend;
use holon_loro::loro_backend::NewBlockWithProperties;
use holon_loro::loro_backend::snapshot_blocks_from_doc;
use holon_loro::loro_entity_operations::ENTITY_ROOT_PREFIX;
use holon_loro::loro_entity_operations::TOMBSTONE_KEY;
use holon_loro::loro_sync_controller::SIDECAR_FILENAME;
use holon_loro::pairing_swap;
use holon_loro::pairing_swap::PairingMarker;
use holon_loro::peer_versions;
use holon_loro::peer_versions::PeerVersions;
use holon_loro::shared_tree::SharedTreeId;
use holon_loro::shared_tree::create_mount_node;
use holon_loro::update_log;
use holon_pbt_core::part_runner::part_runner;
use loro::LoroValue;
use proptest::prelude::*;

const OWNER: u64 = 7;
const STAMP: &str = "20261226T080000.000Z";
/// Of an archive that an older pairing left.
const OLDER: &str = "20250101T080000.000Z";

#[derive(Debug, Clone, Copy)]
enum Fault {
    /// The process ends after the step.
    Stop(Step),
    Error(Step),
}

/// How far the index followed this device's own store, by its watermark file.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Index {
    NoFile,
    Behind,
    /// The store lost an edit that the index has.
    Ahead,
}

#[derive(Debug, Clone)]
struct Case {
    owner_is_cut: bool,
    /// The person typed nothing before the copy.
    own_is_empty: bool,
    /// The own store also has blocks whose parent the owner's store lacks.
    own_has_orphans: bool,
    /// The file sync has not read each page file since an earlier join.
    files_unread: bool,
    index: Index,
    /// The person types before each of these starts, as long as the store is
    /// still this device's own.
    starts: Vec<Fault>,
}

fn case() -> impl Strategy<Value = Case> {
    let step = || proptest::sample::select(Step::ALL.to_vec());
    let fault = prop_oneof![step().prop_map(Fault::Stop), step().prop_map(Fault::Error)];
    let index = proptest::sample::select(vec![Index::NoFile, Index::Behind, Index::Ahead]);
    (
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        index,
        proptest::collection::vec(fault, 0..5),
    )
        .prop_map(
            |(owner_is_cut, own_is_empty, own_has_orphans, files_unread, index, starts)| Case {
                owner_is_cut,
                own_is_empty,
                own_has_orphans,
                files_unread,
                index,
                starts,
            },
        )
}

type Blocks = BTreeMap<String, String>;

async fn add(store: &LoroDocumentStore, parent_id: EntityUri, id: &str) {
    let doc = store.get_doc(DocScope::Global).await.expect("the document");
    LoroBackend::from_document(doc, Arc::new(SystemClock))
        .create_blocks_with_properties(vec![NewBlockWithProperties {
            parent_id,
            id: EntityUri::block(id),
            content: BlockContent::text(id),
            properties: HashMap::new(),
            edges: BlockEdges::default(),
        }])
        .await
        .expect("the block");
    store.save_all().await.expect("the save");
}

fn typed_in(session: &str) -> [String; 2] {
    [session.to_string(), format!("{session}-in-the-log")]
}

/// One session of the person, who types two blocks. The first save of a session
/// writes the snapshot, so only the update log holds the second block.
async fn session(store_dir: &Path, id: &str) -> [String; 2] {
    let store = LoroDocumentStore::new(store_dir.to_path_buf());
    let typed = typed_in(id);
    add(&store, EntityUri::no_parent(), &typed[0]).await;
    add(&store, EntityUri::no_parent(), &typed[1]).await;
    let log = update_log::log_path(&pairing_swap::global_snapshot(store_dir));
    assert!(update_log::holds_records(&log).expect("the log"), "{id}");
    typed
}

/// A day page with a note. The join takes no `journals` block over, because a
/// start seeds it, and this owner has none: all three stay in the archive.
const ORPHANS: [&str; 3] = ["journals", "phone-day", "phone-note"];

async fn orphans_session(store_dir: &Path) -> [String; 3] {
    let store = LoroDocumentStore::new(store_dir.to_path_buf());
    let [journals, day, note] = ORPHANS;
    add(&store, EntityUri::no_parent(), journals).await;
    add(&store, EntityUri::block(journals), day).await;
    add(&store, EntityUri::block(day), note).await;
    ORPHANS.map(String::from)
}

fn blocks(dir: &Path) -> Blocks {
    let (doc, _) = update_log::read_persisted(&pairing_swap::global_snapshot(dir))
        .unwrap_or_else(|e| panic!("the store in {}: {e:#}", dir.display()));
    snapshot_blocks_from_doc(&doc)
        .into_iter()
        .map(|(id, snap)| (id, snap.block.content))
        .collect()
}

fn all(ids: &[String]) -> Blocks {
    ids.iter()
        .map(|id| (format!("block:{id}"), id.clone()))
        .collect()
}

fn files(dir: &Path) -> Vec<Option<Vec<u8>>> {
    let snapshot = pairing_swap::global_snapshot(dir);
    [
        update_log::log_path(&snapshot),
        snapshot,
        peer_versions::ledger_path(dir),
        dir.join(pairing_swap::RECORD_NAME),
        dir.join(SIDECAR_FILENAME),
        dir.join(FILES_UNREAD),
    ]
    .iter()
    .map(|file| std::fs::read(file).ok())
    .collect()
}

fn write_watermark(dir: &Path, index: Index) {
    let (own, _) = update_log::read_persisted(&pairing_swap::global_snapshot(dir))
        .expect("this device's own store");
    let synced = match index {
        Index::NoFile => return,
        Index::Behind => own.oplog_frontiers(),
        Index::Ahead => loro::Frontiers::from_id(loro::ID::new(own.peer_id(), i32::MAX - 1)),
    };
    std::fs::write(dir.join(SIDECAR_FILENAME), synced.encode()).expect("the watermark");
}

/// What a start asks before it trusts the hash of a page file: does the store
/// hold all that the index has? Without a watermark nothing says so.
fn store_holds_the_index(dir: &Path) -> bool {
    let Ok(bytes) = std::fs::read(dir.join(SIDECAR_FILENAME)) else {
        return false;
    };
    let synced = loro::Frontiers::decode(&bytes).expect("a watermark");
    let (doc, _) =
        update_log::read_persisted(&pairing_swap::global_snapshot(dir)).expect("the store");
    synced.iter().all(|id| doc.oplog_vv().includes_id(id))
}

fn archive(dir: &Path, stamp: &str) -> PathBuf {
    dir.join("archive").join(stamp)
}

/// A store with a document and no block.
async fn empty_session(dir: &Path) {
    let store = LoroDocumentStore::new(dir.to_path_buf());
    store.get_doc(DocScope::Global).await.expect("the document");
    store.save_all().await.expect("the save");
}

/// A device with its own store, the archive of an older pairing, and a complete
/// copy of the owner's store.
async fn ready(dir: &Path, owner_is_cut: bool) -> PathBuf {
    let owner = tempfile::tempdir().expect("the owner's folder");
    session(owner.path(), "owner").await;
    ready_from(owner.path(), dir, owner_is_cut).await
}

async fn ready_from(owner: &Path, dir: &Path, owner_is_cut: bool) -> PathBuf {
    let (doc, _) = update_log::read_persisted(&pairing_swap::global_snapshot(owner))
        .expect("the owner's store");
    let form = if owner_is_cut {
        loro::ExportMode::shallow_snapshot_owned(doc.oplog_frontiers())
    } else {
        loro::ExportMode::Snapshot
    };
    let staging = dir.join(format!("{}{STAMP}", pairing_swap::STAGING_PREFIX));
    std::fs::create_dir_all(&staging).expect("the staging folder");
    let copy = pairing_swap::global_snapshot(&staging);
    std::fs::write(copy, doc.export(form).expect("the copy")).expect("the copy");

    session(&archive(dir, OLDER), "older").await;
    let own = PeerVersions::open(dir).expect("the ledger");
    PeerVersions::create(&staging, own.device())
        .expect("the ledger of the copy")
        .record(&PeerVersions::in_memory(OWNER).hello(&doc.oplog_vv()))
        .expect("the version of the owner");
    let marker = PairingMarker {
        archive: archive(dir, STAMP),
        staging: staging.clone(),
        owner: "owner".to_string(),
        started_at: STAMP.to_string(),
    };
    pairing_swap::write_marker(dir, &marker).expect("the marker");
    staging
}

/// One start. `None` when it stopped.
fn start(dir: &Path, fault: Option<Fault>) -> Option<AtStart> {
    let mut after = |step| match fault {
        Some(Fault::Stop(at)) if at == step => panic!("a stop after {step:?}"),
        Some(Fault::Error(at)) if at == step => anyhow::bail!("an error after {step:?}"),
        _ => Ok(()),
    };
    let start = || finish_ready_join(dir, Arc::new(SystemClock), &mut after);
    std::panic::catch_unwind(AssertUnwindSafe(start))
        .ok()
        .map(|end| end.expect("no store is mixed"))
}

async fn check(case: Case) {
    let dir = tempfile::tempdir().expect("the device's folder");
    let dir = dir.path();
    let mut ids = Vec::new();
    if case.own_is_empty {
        empty_session(dir).await;
    } else {
        ids.extend(session(dir, "first").await);
    }
    if case.own_has_orphans {
        ids.extend(orphans_session(dir).await);
    }
    ready(dir, case.owner_is_cut).await;
    let older = files(&archive(dir, OLDER));
    write_watermark(dir, case.index);
    if case.files_unread {
        std::fs::write(dir.join(FILES_UNREAD), b"").expect("the note of an earlier join");
    }
    let owners = PeerVersions::open(&dir.join(format!("staging-{STAMP}")))
        .expect("the ledger of the copy")
        .known();

    // A stop leaves the files to the next start: nobody opens them between.
    let mut stopped = false;
    let mut joined = false;
    for (n, fault) in case.starts.iter().enumerate() {
        if !stopped {
            ids.extend(session(dir, &format!("typed-{n}")).await);
        }
        let before = files(dir);
        match start(dir, Some(*fault)) {
            None => stopped = true,
            Some(AtStart::Failed(why)) => {
                assert!(format!("{why:#}").contains("an error after"), "{why:#}");
                assert_eq!(
                    blocks(dir),
                    all(&ids),
                    "{fault:?} changed the own store: {case:?}"
                );
                if !stopped {
                    assert!(files(dir) == before, "{fault:?} changed a file: {case:?}");
                }
                stopped = false;
            }
            // The stops before this start were past the step of the fault.
            Some(AtStart::Joined { .. }) => {
                assert!(stopped, "{fault:?} did not come: {case:?}");
                joined = true;
                break;
            }
            Some(other) => panic!("{fault:?}: {other:?}: {case:?}"),
        }
    }
    if !joined {
        let end = start(dir, None);
        assert!(
            matches!(end, Some(AtStart::Joined { .. })),
            "{end:?}: {case:?}"
        );
    }

    assert_eq!(
        blocks(&archive(dir, STAMP)),
        all(&ids),
        "the archive of this join: {case:?}"
    );
    assert_eq!(
        archive(dir, STAMP).join(FILES_UNREAD).exists(),
        case.files_unread,
        "the note in the archive: {case:?}"
    );
    assert!(dir.join(FILES_UNREAD).exists(), "no note: {case:?}");
    assert!(files(&archive(dir, OLDER)) == older, "{case:?}");
    ids.retain(|id| !ORPHANS.contains(&id.as_str()));
    ids.extend(typed_in("owner"));
    assert_eq!(blocks(dir), all(&ids), "the joined store: {case:?}");
    assert_eq!(PeerVersions::open(dir).unwrap().known(), owners, "{case:?}");
    assert_eq!(
        store_holds_the_index(dir),
        case.index == Index::Behind,
        "the next start reads each page file again exactly when the own store had lost an edit, \
         or nothing says that it had not: {case:?}"
    );
    let owed = || {
        let record = pairing_swap::read_record(dir).unwrap();
        let marker = pairing_swap::read_marker(dir).unwrap();
        assert_ne!(record.is_some(), marker.is_some(), "{case:?}");
        marker.is_some()
    };
    assert_eq!(
        owed(),
        case.own_has_orphans,
        "the marker stays exactly as long as the archive has blocks that the store lacks: {case:?}"
    );
    let left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with(pairing_swap::STAGING_PREFIX))
        .collect();
    assert!(left.is_empty(), "{left:?} is left: {case:?}");
    let next = start(dir, None);
    if case.own_has_orphans {
        assert!(matches!(next, Some(AtStart::ReimportOwed(_))), "{next:?}");
    } else {
        assert!(matches!(next, Some(AtStart::NoJoin)), "{next:?}");
    }
    assert_eq!(
        owed(),
        case.own_has_orphans,
        "after one more start: {case:?}"
    );

    // The joined store goes on: an edit is there after the next open.
    ids.extend(session(dir, "later").await);
    assert_eq!(blocks(dir), all(&ids), "{case:?}");
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Runtime::new().expect("a runtime")
}

fn run(case: Case) {
    runtime().block_on(check(case));
}

/// The fault at `second`, alone and after a stop at each step.
fn check_last_fault(second: Fault) {
    for (files_unread, own_has_orphans) in [(false, false), (true, false), (false, true)] {
        run(Case {
            owner_is_cut: false,
            own_is_empty: false,
            own_has_orphans,
            files_unread,
            index: Index::Behind,
            starts: vec![second],
        });
    }
    for first in Step::ALL.map(Fault::Stop) {
        run(Case {
            owner_is_cut: true,
            own_is_empty: true,
            own_has_orphans: false,
            files_unread: true,
            index: Index::Ahead,
            starts: vec![first, second],
        });
    }
}

/// Each step, once with a stop and once with an error, alone and after a stop
/// at each step. One test per fault, so that each stays far below the time
/// limit of a test.
mod a_start_that_stops_or_fails_at_a_step_loses_nothing {
    use super::*;

    macro_rules! last_fault_at {
        ($($name:ident => $step:expr;)*) => {
            const _: () = assert!([$($step),*].len() == Step::ALL.len());
            $(
                mod $name {
                    use super::*;

                    #[test]
                    fn stops() {
                        check_last_fault(Fault::Stop($step));
                    }

                    #[test]
                    fn fails() {
                        check_last_fault(Fault::Error($step));
                    }
                }
            )*
        };
    }

    last_fault_at! {
        archived => Step::Archived;
        built => Step::Built;
        committed => Step::Committed;
        placed_1 => Step::Placed(1);
        placed_2 => Step::Placed(2);
        placed_3 => Step::Placed(3);
        placed_4 => Step::Placed(4);
        placed_5 => Step::Placed(5);
        placed_6 => Step::Placed(6);
        placed_7 => Step::Placed(7);
    }
}

fn check_drawn(part: usize) {
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(16)
    };
    let result = part_runner(config, part).run(&case(), |case| {
        run(case);
        Ok(())
    });
    if let Err(red) = result {
        panic!("{red}");
    }
}

/// 64 drawn cases in four parts, so that each part stays far below the time
/// limit of a test.
mod starts_that_stop_or_fail_lose_nothing {
    use super::*;

    #[test]
    fn drawn_1() {
        check_drawn(0);
    }

    #[test]
    fn drawn_2() {
        check_drawn(1);
    }

    #[test]
    fn drawn_3() {
        check_drawn(2);
    }

    #[test]
    fn drawn_4() {
        check_drawn(3);
    }
}

/// One state, nothing to draw: the document of the own store is gone, and an
/// older pairing left an archive with one.
#[test]
fn a_device_without_a_document_takes_none_from_an_older_archive() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        ready(dir, false).await;
        let older = files(&archive(dir, OLDER));

        let end = start(dir, None);
        assert!(matches!(end, Some(AtStart::Failed(_))), "{end:?}");
        assert!(!pairing_swap::global_snapshot(dir).exists());

        let mut ids = session(dir, "typed").await.to_vec();
        let end = start(dir, None);
        assert!(matches!(end, Some(AtStart::Joined { .. })), "{end:?}");
        ids.extend(typed_in("owner"));
        assert_eq!(blocks(dir), all(&ids));
        assert!(files(&archive(dir, OLDER)) == older);
    });
}

/// A copy that stopped before it was ready has a folder and no marker. The next
/// start removes the folder and touches nothing else. Fixed cases: nothing of
/// the copy, a part of it, all of it.
#[test]
fn a_copy_that_was_never_ready_is_gone_after_the_next_start() {
    runtime().block_on(async {
        for parts in 0..=2 {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            session(dir, "first").await;
            let staging = ready(dir, false).await;
            pairing_swap::remove_marker(dir).unwrap();
            let copy = pairing_swap::global_snapshot(&staging);
            let mut came = std::fs::read(&copy).unwrap();
            came.truncate(came.len() * parts / 2);
            std::fs::write(&copy, came).unwrap();
            let (own, older) = (files(dir), files(&archive(dir, OLDER)));

            let end = start(dir, None);
            assert!(matches!(end, Some(AtStart::NoJoin)), "{parts}: {end:?}");
            assert!(!staging.exists(), "{parts}: the copy stays on the disk");
            assert!(files(dir) == own, "{parts}: the own store changed");
            assert!(files(&archive(dir, OLDER)) == older, "{parts}");
        }
    });
}

/// One state, nothing to draw: a share that the person opened after the copy.
#[test]
fn a_device_with_an_open_share_keeps_its_own_store() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().unwrap();
        session(dir.path(), "first").await;
        let staging = ready(dir.path(), false).await;
        let store = LoroDocumentStore::new(dir.path().to_path_buf());
        let doc = store.get_doc(DocScope::Global).await.unwrap();
        doc.with_write(holon_loro::WriteOrigin::BlockOps, |txn| {
            let tree = txn.get_tree(holon_loro::loro_backend::TREE_NAME);
            let share = SharedTreeId::root();
            let mount = create_mount_node(&tree, None, &share, loro::TreeID::new(1, 0))?;
            holon_loro::write_stable_id(txn, mount, "shared-page")
        })
        .expect("the mount");
        store.save_all().await.unwrap();
        let before = files(dir.path());

        let end = start(dir.path(), None);
        let Some(AtStart::Failed(why)) = end else {
            panic!("joined over an open share: {end:?}");
        };
        assert!(format!("{why:#}").contains("share"), "{why:#}");
        assert!(files(dir.path()) == before);
        assert!(staging.exists(), "the copy waits");
    });
}

/// What can stand under one key of a stored map.
#[derive(Debug, Clone)]
enum Held {
    Value(LoroValue),
    Map,
    List,
    MovableList,
    Text,
    Tree,
    Counter,
}

impl Held {
    fn put(&self, map: &loro::LoroMap, key: &str) -> anyhow::Result<()> {
        match self {
            Held::Value(value) => map.insert(key, value.clone())?,
            Held::Map => drop(map.insert_container(key, loro::LoroMap::new())?),
            Held::List => drop(map.insert_container(key, loro::LoroList::new())?),
            Held::MovableList => drop(map.insert_container(key, loro::LoroMovableList::new())?),
            Held::Text => drop(map.insert_container(key, loro::LoroText::new())?),
            Held::Tree => drop(map.insert_container(key, loro::LoroTree::new())?),
            Held::Counter => drop(map.insert_container(key, loro::LoroCounter::new())?),
        }
        Ok(())
    }
}

/// Where in a stored row the drawn thing stands.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    Row,
    Field,
    Tombstone,
    Properties,
    Property,
}

/// One stored person. Every version of Holon that can pair may have written it.
#[derive(Debug, Clone)]
struct Row {
    place: Place,
    held: Held,
}

const PROPERTY_TEXTS: [(&str, bool); 5] = [
    ("\"Bo\"", true),
    ("{\"a\":[1]}", true),
    ("Bo", false),
    ("", false),
    ("{\"__holon_kind\":\"unheard-of\",\"v\":\"Bo\"}", false),
];

impl Row {
    fn any() -> impl Strategy<Value = Row> {
        let place = proptest::sample::select(vec![
            Place::Row,
            Place::Field,
            Place::Tombstone,
            Place::Properties,
            Place::Property,
        ]);
        let text = proptest::sample::select(PROPERTY_TEXTS.map(|(text, _)| text).to_vec());
        let value = prop_oneof![
            Just(LoroValue::Null),
            any::<bool>().prop_map(LoroValue::from),
            any::<i64>().prop_map(LoroValue::from),
            any::<i32>().prop_map(|n| LoroValue::from(f64::from(n) / 4.0)),
            text.prop_map(LoroValue::from),
            Just(LoroValue::from(vec![LoroValue::from(1)])),
            Just(LoroValue::from(HashMap::from([(
                "a".to_string(),
                LoroValue::from(1)
            )]))),
            Just(LoroValue::from(vec![1u8, 2])),
        ];
        let held = prop_oneof![
            3 => value.prop_map(Held::Value),
            2 => proptest::sample::select(vec![
                Held::Map,
                Held::List,
                Held::MovableList,
                Held::Text,
                Held::Tree,
                Held::Counter,
            ]),
        ];
        (place, held).prop_map(|(place, held)| Row { place, held })
    }

    fn is_known(&self) -> bool {
        let is_cell = |value: &LoroValue| {
            !matches!(
                value,
                LoroValue::List(_) | LoroValue::Map(_) | LoroValue::Binary(_)
            )
        };
        match (self.place, &self.held) {
            (Place::Row | Place::Properties, Held::Map) => true,
            (Place::Row, _) => false,
            (Place::Tombstone, Held::Value(_)) => true,
            (Place::Field | Place::Properties, Held::Value(value)) => is_cell(value),
            (Place::Property, Held::Value(LoroValue::String(text))) => {
                PROPERTY_TEXTS.contains(&(text.as_str(), true))
            }
            _ => false,
        }
    }

    async fn store(&self, dir: &Path, key: &str) {
        let store = LoroDocumentStore::new(dir.to_path_buf());
        let doc = store.get_doc(DocScope::Global).await.expect("the document");
        doc.with_write(holon_loro::WriteOrigin::BlockOps, |txn| {
            let persons = txn.get_map(format!("{ENTITY_ROOT_PREFIX}person").as_str());
            if self.place == Place::Row {
                return self.held.put(&persons, key);
            }
            let person = holon_loro::mergeable_child::ensure_map(&persons, key)?;
            person.insert("email", "someone@example.org")?;
            match self.place {
                Place::Row => unreachable!(),
                Place::Field => self.held.put(&person, "phone"),
                Place::Tombstone => self.held.put(&person, TOMBSTONE_KEY),
                Place::Properties => self.held.put(&person, "properties"),
                Place::Property => {
                    let bag = holon_loro::mergeable_child::ensure_map(&person, "properties")?;
                    self.held.put(&bag, "nickname")
                }
            }
        })
        .expect("the person");
        store.save_all().await.expect("the save");
    }
}

/// The document whose row the drawn thing stands in. The other document holds
/// a plain person of the same id, or no person.
#[derive(Debug, Clone)]
struct RowCase {
    row: Row,
    of_the_owner: bool,
    both_hold_it: bool,
}

async fn check_row(case: RowCase) {
    let (own, owner) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let dir = own.path();
    session(dir, "first").await;
    session(owner.path(), "owner").await;
    let (with, without) = if case.of_the_owner {
        (owner.path(), dir)
    } else {
        (dir, owner.path())
    };
    case.row.store(with, "drawn").await;
    if case.both_hold_it {
        let plain = Row {
            place: Place::Field,
            held: Held::Value("1".into()),
        };
        plain.store(without, "drawn").await;
    }
    ready_from(owner.path(), dir, false).await;
    let before = files(dir);

    let is_read = !case.of_the_owner || case.both_hold_it;
    if case.row.is_known() || !is_read {
        let end = start(dir, None);
        assert!(
            matches!(end, Some(AtStart::Joined { .. })),
            "{end:?}: {case:?}"
        );
        if case.row.place == Place::Row && case.of_the_owner && case.both_hold_it {
            let store = LoroDocumentStore::new(dir.to_path_buf());
            let doc = store.get_doc(DocScope::Global).await.expect("the document");
            let root = format!("{ENTITY_ROOT_PREFIX}person");
            let person = holon_api::EntityName::new("person");
            let joined = doc.with_read(|doc| {
                let persons = doc.get_map(root.as_str());
                holon_loro::loro_entity_operations::read_entity_in(
                    &persons, &root, &person, "drawn",
                )
            });
            let joined = joined.expect("the read").expect("the own person");
            assert_eq!(joined.fields["phone"], holon_api::Value::from("1"));
        }
        return;
    }
    for n in 1..=2 {
        let Some(AtStart::Failed(why)) = start(dir, None) else {
            panic!("start {n} did not end as failed: {case:?}");
        };
        let why = format!("{why:#}");
        assert!(why.contains("person/drawn"), "{why}: {case:?}");
        assert!(!why.contains("example.org"), "{why} tells content");
        assert!(files(dir) == before, "start {n} changed a file: {case:?}");
    }
}

#[test]
fn a_stored_row_of_an_unknown_shape_ends_the_join_and_keeps_the_own_store() {
    let config = ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(96)
    };
    let case =
        (Row::any(), any::<bool>(), any::<bool>()).prop_map(|(row, of_the_owner, both_hold_it)| {
            RowCase {
                row,
                of_the_owner,
                both_hold_it,
            }
        });
    runtime().block_on(check_row(RowCase {
        row: Row {
            place: Place::Row,
            held: Held::Map,
        },
        of_the_owner: true,
        both_hold_it: true,
    }));
    let result = part_runner(config, 0).run(&case, |case| {
        runtime().block_on(check_row(case));
        Ok(())
    });
    if let Err(red) = result {
        panic!("{red}");
    }
}
