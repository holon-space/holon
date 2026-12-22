//! `RecordStore` against the real database file and the real bases folder: a
//! save that ends at any step, a vault of the version before, and parts that
//! cannot be read.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;

use holon_api::Block;
use holon_api::EntityUri;
use holon_api::FieldFormat;
use holon_api::QuantityCell;
use holon_api::RemovedTag;
use holon_api::Value;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::record::*;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::record_store::Pause;
use holon_file_sync_ports::record_store::RecordStore;
use holon_filesystem::FileSystem;
use holon_filesystem::RealFileSystem;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::FileMeta;
use holon_filesystem::fs_port::FileStamp;
use holon_filesystem::fs_port::ScannedEntries;
use holon_filesystem::fs_port::SlotText;
use holon_filesystem::fs_port::StampedRead;
use holon_filesystem::fs_port::WriteBack;
use holon_filesystem::state_dir::EntryKind;
use holon_turso::turso::DbHandle;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;
use tokio::sync::oneshot;

use crate::setup::run_side_by_side;

const FILE_TABLE: &str = include_str!("../../holon-turso/sql/schema/files.sql");
const HISTORY_TABLE: &str = include_str!("../../holon-turso/sql/schema/history.sql");
const KEYS: [&str; 3] = ["a.org", "d/b.org", "d/e/c.org"];
const TEXTS: [&str; 5] = ["", "* one\n", "* two\n", "* one\n* two\n", "* ü\n"];

struct Db {
    _backend: TursoBackend,
    handle: DbHandle,
    /// How many still hold the database file open.
    holders: Box<dyn Fn() -> usize + Send + Sync>,
}

struct Rig {
    vault: tempfile::TempDir,
    fs: Arc<BadDisk>,
    db: Option<Db>,
    store: Option<RecordStore>,
}

/// The real disk with faults that a test switches on.
#[derive(Default)]
struct BadDisk {
    /// The folder goes when it is listed; with `true` a file takes its name.
    goes: Mutex<Option<(PathBuf, bool)>>,
    no_list: Mutex<Option<PathBuf>>,
    no_read: Mutex<Option<PathBuf>>,
    /// With `NotFound` another program removes the file at the same moment.
    no_remove: Mutex<Option<(PathBuf, std::io::ErrorKind)>>,
    /// The write after this many others fails.
    no_write: Mutex<Option<usize>>,
    writes: AtomicU64,
    no_rename: Mutex<bool>,
}

#[async_trait::async_trait]
impl FileSystem for BadDisk {
    fn list_dir(&self, dir: &Path) -> std::io::Result<Vec<PathBuf>> {
        let goes = {
            let mut goes = self.goes.lock().expect("goes");
            goes.take_if(|(d, _)| d == dir)
        };
        if let Some((_, file_comes)) = goes {
            std::fs::remove_dir_all(dir)?;
            if file_comes {
                std::fs::write(dir, "x")?;
            }
        }
        if self.no_list.lock().expect("no_list").as_deref() == Some(dir) {
            return Err(std::io::Error::other("the disk does not list it"));
        }
        RealFileSystem.list_dir(dir)
    }
    async fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
        RealFileSystem.read_to_string(path).await
    }
    async fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        RealFileSystem.read(path).await
    }
    async fn read_stamped(&self, path: &Path) -> std::io::Result<StampedRead> {
        RealFileSystem.read_stamped(path).await
    }
    async fn write_if_unchanged(
        &self,
        path: &Path,
        expected: &FileStamp,
        contents: &[u8],
    ) -> std::io::Result<WriteBack> {
        RealFileSystem
            .write_if_unchanged(path, expected, contents)
            .await
    }
    async fn write(&self, path: &Path, contents: &[u8]) -> std::io::Result<()> {
        let fails = {
            let mut left = self.no_write.lock().expect("no_write");
            let fails = *left == Some(0);
            *left = left.and_then(|n| n.checked_sub(1));
            fails
        };
        if fails {
            return Err(std::io::ErrorKind::StorageFull.into());
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        RealFileSystem.write(path, contents).await
    }
    async fn remove(&self, path: &Path) -> std::io::Result<()> {
        let fails = self.no_remove.lock().expect("no_remove").clone();
        match fails {
            Some((file, kind)) if file == path => {
                if kind == std::io::ErrorKind::NotFound {
                    std::fs::remove_file(path)?;
                }
                Err(kind.into())
            }
            _ => RealFileSystem.remove(path).await,
        }
    }
    async fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        if *self.no_rename.lock().expect("no_rename") {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        RealFileSystem.rename(from, to).await
    }
    async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir_all(path).await
    }
    fn create_dir(&self, path: &Path) -> std::io::Result<()> {
        RealFileSystem.create_dir(path)
    }
    fn entry_at(&self, path: &Path) -> std::io::Result<Option<EntryKind>> {
        RealFileSystem.entry_at(path)
    }
    async fn read_own_file(&self, path: &Path) -> std::io::Result<Option<String>> {
        if self.no_read.lock().expect("no_read").as_deref() == Some(path) {
            return Err(std::io::Error::other("the disk does not give it"));
        }
        RealFileSystem.read_own_file(path).await
    }
    async fn read_exchange_slot(
        &self,
        page: &Path,
        recorded: Option<u64>,
    ) -> std::io::Result<Option<SlotText>> {
        RealFileSystem.read_exchange_slot(page, recorded).await
    }
    async fn scan_directory(&self, root: &Path) -> std::io::Result<ScannedEntries> {
        RealFileSystem.scan_directory(root).await
    }
    async fn metadata(&self, path: &Path) -> std::io::Result<FileMeta> {
        RealFileSystem.metadata(path).await
    }
    fn exists(&self, path: &Path) -> bool {
        RealFileSystem.exists(path)
    }
    fn canonicalize(&self, path: &Path) -> std::io::Result<PathBuf> {
        RealFileSystem.canonicalize(path)
    }
}

fn db_path(vault: &Path) -> std::path::PathBuf {
    vault.join(".holon-test.db")
}

async fn open_db(path: &Path) -> Db {
    let db = TursoBackend::open_database(path).expect("open the database file");
    let file = Arc::downgrade(&db);
    let (backend, handle) = TursoBackend::new(db, broadcast::channel(64).0).expect("backend");
    Db {
        _backend: backend,
        handle,
        holders: Box::new(move || file.strong_count()),
    }
}

impl Rig {
    async fn new() -> Self {
        let vault = tempfile::tempdir().expect("temp vault");
        let db = open_db(&db_path(vault.path())).await;
        let sql: String = [FILE_TABLE, HISTORY_TABLE]
            .iter()
            .flat_map(|t| t.lines())
            .map(|l| l.split_once("--").map_or(l, |(code, _)| code))
            .collect::<Vec<_>>()
            .join("\n");
        for ddl in sql.split(';').filter(|s| !s.trim().is_empty()) {
            db.handle
                .execute_ddl(ddl)
                .await
                .expect("the file and history tables of today");
        }
        let mut rig = Self {
            vault,
            fs: Arc::default(),
            db: Some(db),
            store: None,
        };
        rig.open_store().await;
        // The first load of an empty vault makes `.holon/`; a save needs it.
        rig.store().load().await.expect("the first load");
        rig
    }

    async fn open_store(&mut self) {
        let handle = self.db.as_ref().expect("db").handle.clone();
        self.store = Some(
            RecordStore::open(
                handle,
                self.vault.path(),
                self.fs.clone(),
                Arc::new(holon_api::SystemClock),
            )
            .await
            .expect("open the record store"),
        );
    }

    fn store(&self) -> &RecordStore {
        self.store.as_ref().expect("store")
    }

    fn handle(&self) -> &DbHandle {
        &self.db.as_ref().expect("db").handle
    }

    /// The end of the process: all is dropped, and opened again from the disk.
    async fn reopen(&mut self) {
        self.store = None;
        let db = self.db.take().expect("db");
        db.handle.shutdown().await.expect("shutdown");
        let Db {
            _backend,
            handle,
            holders,
        } = db;
        drop(handle);
        drop(_backend);
        // The engine keeps one open instance per path while anyone holds it.
        while holders() > 0 {
            tokio::task::yield_now().await;
        }
        self.db = Some(open_db(&db_path(self.vault.path())).await);
        self.open_store().await;
    }

    fn bases(&self) -> BaseSidecars {
        BaseSidecars::new(self.vault.path(), Arc::new(RealFileSystem))
    }
}

// ---- the model: what the test saved ----

#[derive(Debug, Clone, Default, PartialEq)]
struct Model {
    files: BTreeMap<FileKey, FileRecord>,
    slots: BTreeMap<SlotName, SlotRow>,
    no_file: BTreeMap<PageId, NoFile>,
    notes: Vec<LineNote>,
    /// The pages with a create event in the history table.
    history: BTreeSet<PageId>,
}

impl Model {
    fn of(loaded: Loaded) -> Self {
        let mut m = Self {
            notes: loaded.notes,
            ..Self::default()
        };
        let mut pages = BTreeSet::new();
        for f in loaded.files {
            assert!(pages.insert(f.page.clone()), "two files of {:?}", f.page);
            assert!(
                m.files.insert(f.file.clone(), f).is_none(),
                "two records of one file"
            );
        }
        for s in loaded.slots {
            assert!(
                m.slots.insert(s.name.clone(), s).is_none(),
                "two rows of one slot"
            );
        }
        for n in loaded.no_file {
            assert!(
                m.no_file.insert(n.page.clone(), n).is_none(),
                "two no-file rows"
            );
        }
        m
    }

    fn apply(&mut self, change: &RecordChange) {
        match change {
            // A file without a record loads without one, marked or not.
            RecordChange::Mark { file, text } => {
                if let Some(f) = self.files.get_mut(file) {
                    f.being_taken_in = Some(*text)
                }
            }
            RecordChange::Record(r) => {
                self.files.insert(r.file.clone(), (**r).clone());
            }
            RecordChange::End(k) => {
                self.files.remove(k);
            }
            RecordChange::Slot(s) => {
                self.slots.insert(s.name.clone(), s.clone());
            }
            RecordChange::EndSlot(n) => {
                self.slots.remove(n);
            }
            RecordChange::NoFile(n) => {
                self.no_file.insert(n.page.clone(), n.clone());
            }
            RecordChange::EndNoFile(p) => {
                self.no_file.remove(p);
            }
            RecordChange::Notes(n) => self.notes = n.clone(),
            RecordChange::History { page, .. } => {
                self.history.insert(page.clone());
            }
        }
    }
}

// ---- generators ----

fn key(i: usize) -> FileKey {
    FileKey::parse(KEYS[i]).expect("a key")
}

fn page(i: usize) -> PageId {
    EntityUri::block(&format!("p{i}"))
}

fn line(i: usize) -> EntityUri {
    EntityUri::block(&format!("l{i}"))
}

fn text() -> impl Strategy<Value = Arc<str>> {
    (0..TEXTS.len()).prop_map(|i| Arc::from(TEXTS[i]))
}

fn stamp() -> impl Strategy<Value = Stamp> {
    (-2i128..3, 0u64..3, 0u64..3).prop_map(|(modified_ns, size, inode)| Stamp {
        modified_ns: modified_ns * 1_000_000_000_000_000_000_000,
        size,
        inode,
    })
}

fn shown() -> impl Strategy<Value = Shown> {
    (text(), stamp()).prop_map(|(text, stamp)| Shown { text, stamp })
}

fn reason() -> impl Strategy<Value = Reason> {
    prop_oneof![Just("gone"), Just("other bytes")].prop_map(|r| Reason(r.to_string()))
}

fn base() -> impl Strategy<Value = Base> {
    prop_oneof![
        Just(Base::None),
        (text(), prop::option::of(stamp())).prop_map(|(text, stamp)| Base::Known { text, stamp }),
        reason().prop_map(Base::NotKnown),
    ]
}

fn hash() -> impl Strategy<Value = TextHash> {
    (0..TEXTS.len()).prop_map(|i| TextHash::of(TEXTS[i]))
}

const SLOTS: [&str; 4] = [
    ".holon/slots/k.0",
    ".holon/slots/k.1",
    "d/.holon-slots/k.2",
    "d/.b.org.holon-tmp-0-0",
];

fn taken() -> impl Strategy<Value = TakenText> {
    prop_oneof![
        3 => hash().prop_map(TakenText::Known),
        1 => Just(TakenText::NotKnown),
    ]
}

fn slot_name() -> impl Strategy<Value = SlotName> {
    (0..SLOTS.len()).prop_map(|i| SlotName(SLOTS[i].to_string()))
}

fn open_write(k: FileKey) -> impl Strategy<Value = OpenWrite> {
    let change = prop_oneof![
        text().prop_map({
            let k = k.clone();
            move |text| FileChange::New {
                path: k.clone(),
                text,
            }
        }),
        (shown(), text()).prop_map({
            let k = k.clone();
            move |(expect, text)| FileChange::Exchange {
                path: k.clone(),
                expect,
                text,
            }
        }),
        shown().prop_map(move |expect| FileChange::Remove {
            path: k.clone(),
            expect,
        }),
    ];
    (
        change,
        prop::collection::btree_set((0usize..4).prop_map(line), 0..3),
        slot_name(),
    )
        .prop_map(|(change, lines, slot)| OpenWrite {
            change,
            lines,
            slot,
        })
}

/// A property of each kind; the short texts are the same for the kinds that
/// hold a text.
fn value() -> impl Strategy<Value = Value> {
    let word = || "[1a]{0,2}";
    let leaf = prop_oneof![
        Just(Value::Null),
        Just(Value::Removed(RemovedTag)),
        any::<bool>().prop_map(Value::Boolean),
        any::<i64>().prop_map(Value::Integer),
        prop_oneof![any::<f64>(), Just(1.0)].prop_map(Value::Float),
        word().prop_map(Value::String),
        word().prop_map(Value::DateTime),
        word().prop_map(Value::Json),
        prop_oneof![Just("2kg"), Just("2 kg")].prop_map(|text| {
            let format = FieldFormat::named("tsl_count").expect("a format of today");
            Value::Quantity(QuantityCell::parse(format, text.to_string()).expect("a count"))
        }),
    ];
    leaf.prop_recursive(2, 6, 3, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..3).prop_map(Value::Array),
            prop::collection::hash_map("[a-c]", inner, 0..3).prop_map(Value::Object),
        ]
    })
}

fn stored_block() -> impl Strategy<Value = StoredBlock> {
    (
        0usize..4,
        0usize..3,
        prop::option::of(0usize..4),
        prop::collection::hash_map("[a-c]", value(), 0..3),
    )
        .prop_map(
            |(l, p, after, properties): (_, _, _, HashMap<String, Value>)| StoredBlock {
                block: Block {
                    properties,
                    ..Block::new_text(line(l), page(p), TEXTS[l % TEXTS.len()])
                },
                place: Place {
                    parent: page(p),
                    after: after.map(line),
                },
            },
        )
}

fn mark() -> impl Strategy<Value = LineMark> {
    prop_oneof![
        Just(LineMark::Copy),
        Just(LineMark::ReadOnly),
        (
            prop::option::of(stored_block().prop_map(Box::new)),
            prop::option::of((0u64..40_000).prop_map(Duration::from_millis)),
        )
            .prop_map(|(was, left)| LineMark::Waits { was, left }),
    ]
}

fn cause() -> impl Strategy<Value = Cause> {
    prop_oneof![
        (0usize..3).prop_map(|i| Cause::SecondFile { home: key(i) }),
        Just(Cause::Emptied),
        reason().prop_map(Cause::NoPage),
        reason().prop_map(Cause::CannotWrite),
        Just(Cause::ShareNotHere),
        (0usize..4, 0usize..3).prop_map(|(l, p)| Cause::LineOfAnotherPage {
            line: line(l),
            page: page(p),
        }),
        reason().prop_map(Cause::NoPath),
        (0usize..3).prop_map(|p| Cause::PathTaken { by: page(p) }),
        reason().prop_map(Cause::DiskRefuses),
        (0usize..4).prop_map(|l| Cause::WouldLose { line: line(l) }),
        slot_name().prop_map(|slot| Cause::SecondNameOfSlot { slot }),
    ]
}

fn wait() -> impl Strategy<Value = Wait> {
    let row = prop_oneof![
        (0usize..3).prop_map(|i| Row::Record(key(i))),
        (0usize..3).prop_map(|i| Row::OnDisk(key(i))),
        (0usize..3).prop_map(|i| Row::Page(page(i))),
        slot_name().prop_map(Row::Slot),
    ];
    (row, prop::option::of(hash())).prop_map(|(row, held)| Wait { row, held })
}

fn owed() -> impl Strategy<Value = Owed> {
    prop_oneof![
        Just(Owed::Rows),
        Just(Owed::Images),
        (0u64..3).prop_map(|n| Owed::HistoryEntry(ChangeNo(n))),
        Just(Owed::Command(Wrote::File)),
        Just(Owed::Command(Wrote::Removal)),
    ]
}

/// No other file has a page of this one: the core saves one file for a page.
fn record(i: usize) -> impl Strategy<Value = FileRecord> {
    let k = key(i);
    (
        (
            prop_oneof![Just(i), Just(i + KEYS.len())],
            base(),
            prop::option::of(prop_oneof![Just("v1"), Just("v2")]),
            prop::option::of(prop_oneof![Just("org-1"), Just("")]),
            prop::option::of(taken()),
            prop::option::of(open_write(k.clone())),
        ),
        (
            prop::collection::btree_map((0usize..4).prop_map(line), mark(), 0..3),
            new_ids(),
            prop::option::of(
                (cause(), prop::option::of(hash()), prop::option::of(hash()))
                    .prop_map(|(cause, saw, page)| Refusal { cause, saw, page }),
            ),
            prop::collection::vec(wait(), 0..2),
            prop::collection::btree_set(owed(), 0..3),
        ),
    )
        .prop_map(
            move |(
                (p, base, store, format, being_taken_in, open_write),
                (lines, new_ids, refusal, waits, owes),
            )| FileRecord {
                file: k.clone(),
                page: page(p),
                base,
                store: store.map(|s| StoreVersion(s.to_string())),
                format: format.map(|f| FormatVersion(f.to_string())),
                being_taken_in,
                open_write,
                lines,
                new_ids,
                refusal,
                waits,
                owes,
            },
        )
}

fn new_ids() -> impl Strategy<Value = Vec<NewId>> {
    prop::collection::vec(
        (0usize..4, 0usize..4, hash()).prop_map(|(p, i, text)| NewId {
            place: line(p),
            id: line(i),
            text,
        }),
        0..3,
    )
}

fn slot_row() -> impl Strategy<Value = SlotRow> {
    (
        slot_name(),
        0usize..3,
        0usize..3,
        base(),
        (stamp(), hash()),
        -3i64..3,
        prop::option::of(-3i64..3),
        prop::option::of(prop_oneof![Just("v1"), Just("v2"), Just("")]),
        new_ids(),
        (0u64..10_000).prop_map(Duration::from_millis),
    )
        .prop_map(
            |(name, p, k, old, decided, came_off, changed, store, new_ids, was_page_for)| SlotRow {
                name,
                page: page(p),
                file: key(k),
                old,
                decided,
                came_off: WallTime(came_off),
                changed: changed.map(WallTime),
                store: store.map(|s| StoreVersion(s.to_string())),
                new_ids,
                was_page_for,
            },
        )
}

fn no_file() -> impl Strategy<Value = NoFile> {
    (
        0usize..3,
        prop_oneof![
            Just(WhyNoFile::GoneWithNews),
            (0usize..3, 0usize..3).prop_map(|(p, k)| WhyNoFile::Replaced {
                by: page(p),
                at: key(k),
            }),
        ],
        base(),
    )
        .prop_map(|(p, why, base)| NoFile {
            page: page(p),
            why,
            base,
        })
}

fn note() -> impl Strategy<Value = LineNote> {
    prop_oneof![
        (0usize..4, hash()).prop_map(|(l, seen)| LineNote::PutBack {
            line: line(l),
            seen
        }),
        (0usize..4, any::<bool>()).prop_map(|(l, place)| LineNote::Overruled {
            line: line(l),
            what: if place {
                Overruled::Place
            } else {
                Overruled::Life
            },
        }),
        (
            0usize..4,
            0usize..4,
            prop::collection::btree_map((0usize..4).prop_map(line), hash(), 0..3),
            any::<bool>(),
            prop::collection::btree_set(hash(), 0..2),
        )
            .prop_map(|(n, o, copied, left, told)| LineNote::MovedTo {
                new: line(n),
                from: MovedFrom {
                    old: line(o),
                    doc: if left {
                        StoreDoc::Share("s".to_string())
                    } else {
                        StoreDoc::Global
                    },
                    copied,
                },
                source: if left {
                    SourceLeft::Yes
                } else {
                    SourceLeft::NotYet
                },
                told,
            }),
    ]
}

fn change() -> impl Strategy<Value = RecordChange> {
    prop_oneof![
        5 => (0usize..3).prop_flat_map(record).prop_map(|r| RecordChange::Record(Arc::new(r))),
        1 => (0usize..3).prop_map(|i| RecordChange::End(key(i))),
        2 => (0usize..3, taken()).prop_map(|(i, text)| RecordChange::Mark { file: key(i), text }),
        2 => slot_row().prop_map(RecordChange::Slot),
        1 => slot_name().prop_map(RecordChange::EndSlot),
        1 => no_file().prop_map(RecordChange::NoFile),
        1 => (0usize..3).prop_map(|p| RecordChange::EndNoFile(page(p))),
        2 => prop::collection::vec(note(), 0..3).prop_map(RecordChange::Notes),
        1 => (0usize..3, 0u64..3).prop_map(|(p, no)| RecordChange::History { page: page(p), no: ChangeNo(no) }),
    ]
}

fn changes() -> impl Strategy<Value = Vec<RecordChange>> {
    prop::collection::vec(change(), 1..5)
}

/// What the test does with the store before the next new start.
#[derive(Debug, Clone)]
enum Act {
    Save {
        changes: Vec<RecordChange>,
        stop: Option<usize>,
    },
    /// Saves at once, called in the order of the list; the numbers give the
    /// order of their first polls.
    Group(Vec<(Vec<RecordChange>, u8)>),
    /// The caller drops the save when it is before this step; the save goes on
    /// after `yields`.
    DroppedAtStep {
        changes: Vec<RecordChange>,
        before: usize,
        yields: usize,
    },
    DroppedAfterPolls {
        changes: Vec<RecordChange>,
        polls: usize,
    },
    /// The write of a text after `writes` others fails.
    DiskFull {
        changes: Vec<RecordChange>,
        writes: usize,
    },
    /// The save hangs before this step while the others come.
    Hangs {
        changes: Vec<RecordChange>,
        before: usize,
        other: Vec<RecordChange>,
    },
    Load,
}

fn act() -> impl Strategy<Value = Act> {
    // No text to write: the notes are step 0, the commit is step 1, and step 2
    // is there only when a note goes.
    let with_notes = (prop::collection::vec(note(), 0..3), no_file()).prop_map(|(notes, n)| {
        vec![
            RecordChange::Notes(notes),
            RecordChange::NoFile(NoFile {
                base: Base::None,
                ..n
            }),
        ]
    });
    prop_oneof![
        3 => (with_notes, prop::option::weighted(0.7, 1usize..3))
            .prop_map(|(changes, stop)| Act::Save { changes, stop }),
        4 => (changes(), prop::option::weighted(0.6, 0usize..14))
            .prop_map(|(changes, stop)| Act::Save { changes, stop }),
        3 => prop::collection::vec((changes(), any::<u8>()), 2..5).prop_map(Act::Group),
        3 => (changes(), 0usize..5).prop_map(|(changes, writes)| Act::DiskFull { changes, writes }),
        3 => (changes(), 0usize..8, 0usize..20)
            .prop_map(|(changes, before, yields)| Act::DroppedAtStep { changes, before, yields }),
        4 => (changes(), 0usize..3)
            .prop_map(|(changes, polls)| Act::DroppedAfterPolls { changes, polls }),
        1 => Just(Act::Load),
    ]
}

fn hangs() -> impl Strategy<Value = Act> {
    (changes(), 0usize..4, changes()).prop_map(|(changes, before, other)| Act::Hangs {
        changes,
        before,
        other,
    })
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
}

fn cases(default: u32) -> u32 {
    std::env::var("RECORD_CASES").map_or(default, |v| v.parse().expect("RECORD_CASES is a number"))
}

const END_NAMES: [&str; 24] = [
    "saves that ended well",
    "stops before the commit, read back as before",
    "stops after the commit, read back as after",
    "stops after the notes, before the commit",
    "stops after the commit, a removed note is still there",
    "saves with a mark",
    "marks of a file without a record",
    "marks that replace another text",
    "saves with an open write",
    "saves with a history entry",
    "groups of saves at once",
    "groups polled in another order than called",
    "groups that save one file twice",
    "saves dropped at a step, read back as after",
    "saves that ended before the step of their drop",
    "saves dropped before their first poll",
    "saves dropped after a poll, read back as after",
    "saves dropped in the queue, read back as before",
    "loads without a new start",
    "new starts",
    "writes that failed before the commit, read back as before",
    "writes that failed after the commit, read back as after",
    "saves that hung, with a load and a save that gave up",
    "saves that ended before the step of their hang",
];
/// The ends from this one on need an [`Act::Hangs`].
const HANG_ENDS: usize = 22;
static ENDS: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];

fn count(name: &str) {
    let i = END_NAMES.iter().position(|n| *n == name).expect("a name");
    ENDS[i].fetch_add(1, Ordering::Relaxed);
}

fn print_and_check_counts(names: &[&str], ends: &[AtomicU64]) {
    let mut zero = Vec::new();
    for (name, n) in names.iter().zip(ends) {
        let n = n.load(Ordering::Relaxed);
        println!("COUNT {name}: {n}");
        if n == 0 {
            zero.push(*name);
        }
    }
    assert!(zero.is_empty(), "ends that no case reached: {zero:?}");
}

async fn history(rig: &Rig) -> BTreeSet<PageId> {
    let rows = rig
        .handle()
        .query_positional(
            "SELECT block_id FROM block_history WHERE op_name = 'create'",
            Vec::new(),
        )
        .await
        .expect("read the history");
    let mut pages = BTreeSet::new();
    for row in rows {
        let Some(holon_api::Value::String(id)) = row.get("block_id") else {
            panic!("a history row without a block id: {row:?}");
        };
        assert!(
            pages.insert(EntityUri::parse(id).expect("a page id")),
            "two create events of {id}"
        );
    }
    pages
}

/// The records as a model, from a load that found no damage.
async fn load(rig: &Rig) -> Result<Model, TestCaseError> {
    load_that_tells(rig, 0).await
}

/// [`load`], with this many rows that no record stands for.
async fn load_that_tells(rig: &Rig, rows: usize) -> Result<Model, TestCaseError> {
    let loaded = rig
        .store()
        .load()
        .await
        .map_err(|e| TestCaseError::fail(format!("load: {e}")))?;
    prop_assert!(loaded.lost_slots.is_empty(), "{:?}", loaded.lost_slots);
    prop_assert!(loaded.notes_lost.is_none(), "{:?}", loaded.notes_lost);
    prop_assert_eq!(loaded.damaged.len(), rows, "{:?}", loaded.damaged);
    let mut m = Model::of(loaded);
    m.history = history(rig).await;
    Ok(m)
}

/// What the store may hold, and the ends that lead there.
#[derive(Debug, Clone)]
struct Maybe {
    model: Model,
    ends: Vec<&'static str>,
}

impl Maybe {
    fn then(&self, end: &'static str, changes: &[RecordChange]) -> Self {
        let mut next = self.clone();
        changes.iter().for_each(|c| next.model.apply(c));
        next.ends.push(end);
        next
    }
}

/// The one model that the load gives; its ends count when no other model is
/// the same.
fn found_in(maybe: &[Maybe], found: Model) -> Result<Vec<Maybe>, TestCaseError> {
    let same: Vec<&Maybe> = maybe.iter().filter(|m| m.model == found).collect();
    prop_assert!(
        !same.is_empty(),
        "a load gives what no order of whole saves gives:\nfound {found:#?}\nmaybe {maybe:#?}"
    );
    if let [one] = same[..] {
        one.ends.iter().for_each(|e| count(e));
    }
    Ok(vec![Maybe {
        model: found,
        ends: Vec::new(),
    }])
}

fn note_kinds(changes: &[RecordChange], before: &Model) {
    if changes
        .iter()
        .any(|c| matches!(c, RecordChange::Mark { .. }))
    {
        count("saves with a mark");
    }
    if changes
        .iter()
        .any(|c| matches!(c, RecordChange::Mark { file, .. } if !before.files.contains_key(file)))
    {
        count("marks of a file without a record");
    }
    let replaces = |c: &RecordChange| match c {
        RecordChange::Mark { file, text } => before
            .files
            .get(file)
            .and_then(|f| f.being_taken_in)
            .is_some_and(|b| b != *text),
        _ => false,
    };
    if changes.iter().any(replaces) {
        count("marks that replace another text");
    }
    if changes
        .iter()
        .any(|c| matches!(c, RecordChange::Record(r) if r.open_write.is_some()))
    {
        count("saves with an open write");
    }
    if changes
        .iter()
        .any(|c| matches!(c, RecordChange::History { .. }))
    {
        count("saves with a history entry");
    }
}

fn files_of(changes: &[RecordChange]) -> BTreeSet<FileKey> {
    changes
        .iter()
        .filter_map(|c| match c {
            RecordChange::Mark { file: k, .. } | RecordChange::End(k) => Some(k.clone()),
            RecordChange::Record(r) => Some(r.file.clone()),
            _ => None,
        })
        .collect()
}

fn ended(r: Result<(), RecordError>) -> Result<(), TestCaseError> {
    r.map_err(|e| TestCaseError::fail(format!("a save without a stop: {e}")))
}

async fn save_group(
    rig: &Rig,
    group: &[(Vec<RecordChange>, u8)],
    maybe: &[Maybe],
) -> Result<Vec<Maybe>, TestCaseError> {
    let mut order: Vec<usize> = (0..group.len()).collect();
    order.sort_by_key(|i| (group[*i].1, *i));
    count("groups of saves at once");
    if !order.is_sorted() {
        count("groups polled in another order than called");
    }
    let files: Vec<_> = group.iter().map(|(c, _)| files_of(c)).collect();
    if (1..files.len()).any(|i| files[..i].iter().any(|f| !f.is_disjoint(&files[i]))) {
        count("groups that save one file twice");
    }
    let mut saves: Vec<_> = group
        .iter()
        .map(|(changes, _)| (rig.store().save(changes), None))
        .collect();
    std::future::poll_fn(|cx| {
        for &i in &order {
            let (save, done) = &mut saves[i];
            if done.is_none()
                && let Poll::Ready(r) = save.as_mut().poll(cx)
            {
                *done = Some(r);
            }
        }
        if saves.iter().all(|(_, done)| done.is_some()) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    for (_, done) in saves {
        ended(done.expect("each save ended"))?;
    }
    let mut maybe = maybe.to_vec();
    for i in order {
        maybe = maybe
            .iter()
            .map(|m| m.then("saves that ended well", &group[i].0))
            .collect();
    }
    Ok(maybe)
}

/// The end of `save`, or `None` when it waits at the step of its pause.
async fn until_pause<S>(save: &mut S, at_step: oneshot::Receiver<()>) -> Option<S::Output>
where
    S: Future + Unpin,
{
    tokio::select! {
        biased;
        Ok(()) = at_step => None,
        r = save => Some(r),
    }
}

/// The new notes, then the old ones that the save removes.
fn with_removed(new: &[LineNote], old: &[LineNote]) -> Vec<LineNote> {
    let gone = old.iter().filter(|n| !new.contains(n));
    new.iter().chain(gone).cloned().collect()
}

async fn run_act(rig: &Rig, act: &Act, maybe: Vec<Maybe>) -> Result<Vec<Maybe>, TestCaseError> {
    let all = |end, changes: &[RecordChange]| -> Vec<Maybe> {
        maybe.iter().map(|m| m.then(end, changes)).collect()
    };
    match act {
        Act::Load => {
            let next = found_in(&maybe, load(rig).await?)?;
            count("loads without a new start");
            Ok(next)
        }
        Act::Group(group) => {
            for (changes, _) in group {
                note_kinds(changes, &maybe[0].model);
            }
            save_group(rig, group, &maybe).await
        }
        Act::Save { changes, stop } => {
            note_kinds(changes, &maybe[0].model);
            rig.store().stop_before_step(*stop);
            match (rig.store().save(changes).await, stop) {
                (Ok(()), _) => Ok(all("saves that ended well", changes)),
                (Err(e), None) => Err(TestCaseError::fail(format!("a save without a stop: {e}"))),
                (Err(_), Some(_)) => {
                    let mut next = all("stops before the commit, read back as before", &[]);
                    next.extend(all("stops after the commit, read back as after", changes));
                    let notes = changes.iter().rev().find_map(|c| match c {
                        RecordChange::Notes(n) => Some(n),
                        _ => None,
                    });
                    // The notes are on the disk before the commit, and a
                    // removed one goes after it.
                    for m in &maybe {
                        let Some(new) = notes else { break };
                        let both = RecordChange::Notes(with_removed(new, &m.model.notes));
                        next.push(m.then(
                            "stops after the notes, before the commit",
                            std::slice::from_ref(&both),
                        ));
                        if m.model.notes.iter().any(|n| !new.contains(n)) {
                            let after: Vec<_> = changes.iter().cloned().chain([both]).collect();
                            next.push(m.then(
                                "stops after the commit, a removed note is still there",
                                &after,
                            ));
                        }
                    }
                    Ok(next)
                }
            }
        }
        Act::DiskFull { changes, writes } => {
            // The turn after a dropped save: its writes must not be the ones
            // that fail.
            ended(rig.store().save(&[]).await)?;
            *rig.fs.no_write.lock().expect("no_write") = Some(*writes);
            let saved = rig.store().save(changes).await;
            let failed = rig.fs.no_write.lock().expect("no_write").take().is_none();
            Ok(match (saved, failed) {
                (Err(_), true) => all(
                    "writes that failed before the commit, read back as before",
                    &[],
                ),
                (Ok(()), true) => all(
                    "writes that failed after the commit, read back as after",
                    changes,
                ),
                (saved, false) => {
                    ended(saved)?;
                    all("saves that ended well", changes)
                }
            })
        }
        Act::DroppedAtStep {
            changes,
            before,
            yields,
        } => {
            note_kinds(changes, &maybe[0].model);
            let (reached, at_step) = oneshot::channel();
            let (go, wait) = oneshot::channel();
            rig.store().pause_before_step(Pause {
                before: *before,
                reached,
                go: wait,
            });
            let mut save = rig.store().save(changes);
            let end = until_pause(&mut save, at_step).await;
            drop(save);
            match end {
                Some(r) => {
                    ended(r)?;
                    Ok(all(
                        "saves that ended before the step of their drop",
                        changes,
                    ))
                }
                None => {
                    let yields = *yields;
                    tokio::spawn(async move {
                        for _ in 0..yields {
                            tokio::task::yield_now().await;
                        }
                        // A save that ended with its caller waits for nothing.
                        let _ = go.send(());
                    });
                    Ok(all("saves dropped at a step, read back as after", changes))
                }
            }
        }
        Act::Hangs {
            changes,
            before,
            other,
        } => {
            let (reached, at_step) = oneshot::channel();
            let (go, wait) = oneshot::channel();
            rig.store().pause_before_step(Pause {
                before: *before,
                reached,
                go: wait,
            });
            let mut save = rig.store().save(changes);
            if let Some(r) = until_pause(&mut save, at_step).await {
                ended(r)?;
                return Ok(all(
                    "saves that ended before the step of their hang",
                    changes,
                ));
            }
            rig.store().wait_for_a_turn(Some(Duration::from_millis(5)));
            let others = async { (rig.store().load().await, rig.store().save(other).await) };
            let (loaded, saved) = tokio::time::timeout(Duration::from_secs(10), others)
                .await
                .map_err(|_| TestCaseError::fail("a hanging save holds back all others"))?;
            rig.store().wait_for_a_turn(None);
            prop_assert!(loaded.is_err(), "a load beside a save: {loaded:?}");
            prop_assert!(saved.is_err(), "a save beside a save");
            go.send(()).expect("the save waits");
            ended(save.await)?;
            Ok(all(
                "saves that hung, with a load and a save that gave up",
                changes,
            ))
        }
        Act::DroppedAfterPolls { changes, polls: 0 } => {
            drop(rig.store().save(changes));
            Ok(all("saves dropped before their first poll", &[]))
        }
        Act::DroppedAfterPolls { changes, polls } => {
            let mut save = rig.store().save(changes);
            for _ in 0..*polls {
                let r = std::future::poll_fn(|cx| Poll::Ready(save.as_mut().poll(cx))).await;
                if let Poll::Ready(r) = r {
                    ended(r)?;
                    return Ok(all("saves that ended well", changes));
                }
            }
            drop(save);
            let mut next = all("saves dropped in the queue, read back as before", &[]);
            next.extend(all(
                "saves dropped after a poll, read back as after",
                changes,
            ));
            Ok(next)
        }
    }
}

/// Runs the acts, with a new start after each list of them.
async fn run_starts(starts: Vec<Vec<Act>>) -> Result<(), TestCaseError> {
    let mut rig = Rig::new().await;
    let mut maybe = found_in(
        &[Maybe {
            model: Model::default(),
            ends: Vec::new(),
        }],
        load(&rig).await?,
    )?;
    for acts in starts {
        for act in &acts {
            maybe = run_act(&rig, act, maybe).await?;
        }
        // The turn after a dropped save, which still runs.
        ended(rig.store().save(&[]).await)?;
        rig.reopen().await;
        count("new starts");
        maybe = found_in(&maybe, load(&rig).await?)?;
    }
    Ok(())
}

/// Saves of one process: alone, at once, with a stop before any step, with a
/// caller that drops them. A load, also after all is dropped and opened again
/// from the disk, gives what the saves give one after the other in the order
/// of their first polls, each whole or, for a stopped one, whole or not at
/// all.
#[test]
fn a_record_comes_back_whole_after_a_stop_at_each_step() {
    let rt = runtime();
    let config = Config {
        cases: cases(768),
        failure_persistence: None,
        ..Config::default()
    };
    let starts = || prop::collection::vec(prop::collection::vec(act(), 1..4), 1..4);
    let result = run_side_by_side(config, starts, |starts| rt.block_on(run_starts(starts)));
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&END_NAMES[..HANG_ENDS], &ENDS[..HANG_ENDS]);
}

/// Beside a save that hangs, a load and a save give up with an error and do
/// nothing; the save that hung is whole when it goes on. A test of its own,
/// because it is red without the one turn, whatever that does to the records.
#[test]
fn a_save_that_hangs_holds_back_no_other_for_ever() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(128),
        failure_persistence: None,
        // A case that waits for a save that hangs takes 10 s.
        max_shrink_time: 60_000,
        ..Config::default()
    });
    let acts = prop::collection::vec(prop_oneof![2 => hangs(), 1 => act()], 1..4);
    let starts = prop::collection::vec(acts, 1..3);
    let result = runner.run(&starts, |starts| rt.block_on(run_starts(starts)));
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&END_NAMES[HANG_ENDS..], &ENDS[HANG_ENDS..]);
}

// ---- what a save costs ----

static COST_ENDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const COST_NAMES: [&str; 4] = [
    "small saves with a record",
    "small saves with a mark",
    "small saves with an end",
    "small saves that write a text",
];

/// A save looks at the records and writes the texts of its own changes,
/// whatever the vault holds.
#[test]
fn a_save_costs_what_its_changes_cost() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(48),
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (
        40usize..120,
        prop::collection::vec(record(0), 4),
        prop::collection::vec(
            prop::collection::vec((0usize..120, 0usize..4, 0usize..3), 1..5),
            1..6,
        ),
    );
    let result = runner.run(&draw, |(n, shapes, saves)| {
        rt.block_on(async {
            let mut rig = Rig::new().await;
            let file = |i: usize| FileKey::parse(&format!("n/{i}.org")).expect("a key");
            let record = |i: usize, shape: usize| {
                RecordChange::Record(Arc::new(FileRecord {
                    file: file(i),
                    page: EntityUri::block(&format!("n{i}")),
                    ..shapes[shape].clone()
                }))
            };
            let all: Vec<_> = (0..n).map(|i| record(i, i % shapes.len())).collect();
            let mut model = Model::default();
            all.iter().for_each(|c| model.apply(c));
            ended(rig.store().save(&all).await)?;
            for save in saves {
                let changes: Vec<_> = save
                    .iter()
                    .map(|&(i, shape, kind)| {
                        COST_ENDS[kind].fetch_add(1, Ordering::Relaxed);
                        match kind {
                            0 => record(i % n, shape),
                            1 => RecordChange::Mark {
                                file: file(i % n),
                                text: TakenText::NotKnown,
                            },
                            _ => RecordChange::End(file(i % n)),
                        }
                    })
                    .collect();
                changes.iter().for_each(|c| model.apply(c));
                let before = rig.fs.writes.load(Ordering::Relaxed);
                ended(rig.store().save(&changes).await)?;
                let writes = rig.fs.writes.load(Ordering::Relaxed) - before;
                COST_ENDS[3].fetch_add(u64::from(writes > 0), Ordering::Relaxed);
                // A base and the two texts of an open write; the base and the
                // new text also go to their own places.
                let records = save.iter().filter(|(_, _, kind)| *kind == 0).count();
                prop_assert!(
                    writes <= 5 * records as u64,
                    "{records} records beside {n} write {writes} texts"
                );
                let cost = rig.store().cost_of_last_save();
                prop_assert!(
                    cost.records <= 2 * changes.len() && cost.statements <= 2 * changes.len(),
                    "{} changes beside {n} records cost {cost:?}",
                    changes.len()
                );
            }
            rig.reopen().await;
            prop_assert_eq!(load(&rig).await?, model);
            Ok(())
        })
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&COST_NAMES, &COST_ENDS);
}

// ---- the vault of the version before ----

struct OldFile {
    key: usize,
    page: Option<usize>,
    base: Option<&'static str>,
    read_only: Vec<usize>,
    refusal: bool,
    intent: Option<&'static str>,
}

impl std::fmt::Debug for OldFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OldFile {{ key: {}, page: {:?}, base: {:?}, read_only: {:?}, refusal: {}, intent: {:?} }}",
            self.key, self.page, self.base, self.read_only, self.refusal, self.intent
        )
    }
}

impl Clone for OldFile {
    fn clone(&self) -> Self {
        Self {
            key: self.key,
            page: self.page,
            base: self.base,
            read_only: self.read_only.clone(),
            refusal: self.refusal,
            intent: self.intent,
        }
    }
}

/// A page that more than one old file can name.
const PAGE_OF_TWO: usize = 9;

fn old_file() -> impl Strategy<Value = OldFile> {
    (
        0usize..3,
        prop::option::weighted(0.8, prop_oneof![Just(None), Just(Some(PAGE_OF_TWO))]),
        prop::option::of((0..TEXTS.len()).prop_map(|i| TEXTS[i])),
        prop::collection::vec(0usize..4, 0..3),
        any::<bool>(),
        prop::option::of((0..TEXTS.len()).prop_map(|i| TEXTS[i])),
    )
        .prop_map(|(key, page, base, read_only, refusal, intent)| OldFile {
            key,
            page: page.map(|p| p.unwrap_or(key)),
            base,
            read_only,
            refusal,
            intent,
        })
}

/// Writes a file row as the sync of today writes it.
async fn write_old(rig: &Rig, f: &OldFile) {
    let k = key(f.key);
    let id = EntityUri::file(k.as_str());
    let (name, parent) = match k.as_str().rsplit_once('/') {
        Some((folder, name)) => (name.to_string(), folder.to_string()),
        None => (k.as_str().to_string(), ".".to_string()),
    };
    let bases = rig.bases();
    let base_hash = match f.base {
        Some(text) => bases.put(&id, text).await.expect("put the base"),
        None => String::new(),
    };
    if let Some(text) = f.intent {
        bases.put_intent(&id, text).await.expect("put the intent");
    }
    let members = if f.read_only.is_empty() {
        turso::Value::Null
    } else {
        let ids: Vec<String> = f.read_only.iter().map(|l| line(*l).to_string()).collect();
        turso::Value::Text(serde_json::to_string(&ids).expect("json"))
    };
    let document = match f.page {
        Some(p) => turso::Value::Text(
            holon_filesystem::File::document_id_text(&page(p)).expect("document id"),
        ),
        None => turso::Value::Null,
    };
    rig.handle()
        .transaction(vec![(
            "INSERT INTO file (id, name, parent_id, content_hash, document_id, \
             read_only_blocks, base_hash, exchange_inode) VALUES (?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET content_hash = excluded.content_hash, \
             document_id = excluded.document_id, read_only_blocks = excluded.read_only_blocks, \
             base_hash = excluded.base_hash, exchange_inode = excluded.exchange_inode"
                .to_string(),
            vec![
                turso::Value::Text(id.to_string()),
                turso::Value::Text(name.clone()),
                turso::Value::Text(parent.clone()),
                turso::Value::Text("c0ffee".to_string()),
                document,
                members,
                turso::Value::Text(base_hash),
                turso::Value::Text("77".to_string()),
            ],
        )])
        .await
        .expect("the file row of today");
    if f.refusal {
        let cell = serde_json::json!({
            "format": "org",
            "reason": "not org",
            "modified_ns": 5,
            "len": 7,
        });
        rig.handle()
            .transaction(vec![(
                "INSERT INTO file (id, name, parent_id, ingest_refusal) VALUES (?, ?, ?, ?) \
                 ON CONFLICT(id) DO UPDATE SET ingest_refusal = excluded.ingest_refusal"
                    .to_string(),
                vec![
                    turso::Value::Text(id.to_string()),
                    turso::Value::Text(name),
                    turso::Value::Text(parent),
                    turso::Value::Text(cell.to_string()),
                ],
            )])
            .await
            .expect("the refusal of today");
    }
}

static OLD_ENDS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const OLD_NAMES: [&str; 7] = [
    "old files with a base",
    "old files with an intent",
    "old files without a page",
    "old files saved again",
    "old refusals that a new record ends",
    "old files whose page another file has",
    "old files that have the page before a path in front of them",
];

/// Rows and bases written by the code of today load as records whose new
/// fields are not known; the bases stay on the disk. Of the files that name one
/// page the first that has a base and no refusal has the record, else the
/// first; each other one is told one time.
#[test]
fn a_vault_of_the_version_before_loads_as_not_known() {
    let rt = runtime();
    let config = Config {
        cases: cases(1024),
        failure_persistence: None,
        ..Config::default()
    };
    let draw = || (prop::collection::vec(old_file(), 1..4), record(0));
    let result = run_side_by_side(config, draw, |(old, again)| {
        rt.block_on(async {
            let mut rig = Rig::new().await;
            let mut last: BTreeMap<usize, OldFile> = BTreeMap::new();
            for f in &old {
                write_old(&rig, f).await;
                let entry = last.entry(f.key).or_insert_with(|| f.clone());
                // A second write of the same row keeps what it does not name.
                *entry = OldFile {
                    refusal: entry.refusal || f.refusal,
                    intent: f.intent.or(entry.intent),
                    ..f.clone()
                };
            }
            rig.reopen().await;
            let mut of_two: Vec<usize> = last
                .iter()
                .filter(|(_, f)| f.page == Some(PAGE_OF_TWO))
                .map(|(k, _)| *k)
                .collect();
            of_two.sort_by_key(|k| (last[k].base.is_none() || last[k].refusal, *k));
            let others = of_two.get(1..).unwrap_or_default();
            if others.iter().any(|k| *k < of_two[0]) {
                OLD_ENDS[6].fetch_add(1, Ordering::Relaxed);
            }
            OLD_ENDS[5].fetch_add(others.len() as u64, Ordering::Relaxed);
            let found = load_that_tells(&rig, others.len()).await?;
            for k in others {
                last.remove(k);
            }
            for (k, f) in &last {
                let key = key(*k);
                OLD_ENDS[0].fetch_add(u64::from(f.base.is_some()), Ordering::Relaxed);
                OLD_ENDS[1].fetch_add(u64::from(f.intent.is_some()), Ordering::Relaxed);
                let Some(p) = f.page else {
                    OLD_ENDS[2].fetch_add(1, Ordering::Relaxed);
                    prop_assert!(
                        !found.files.contains_key(&key),
                        "a file without a page has no record"
                    );
                    continue;
                };
                let r = found
                    .files
                    .get(&key)
                    .ok_or_else(|| TestCaseError::fail(format!("no record of {key:?}")))?;
                prop_assert_eq!(&r.page, &page(p));
                prop_assert_eq!(&r.store, &None);
                prop_assert_eq!(&r.format, &None);
                match f.base {
                    None => prop_assert_eq!(&r.base, &Base::None),
                    Some(text) => {
                        prop_assert_eq!(
                            &r.base,
                            &Base::Known {
                                text: Arc::from(text),
                                stamp: None
                            }
                        );
                        let still = rig
                            .bases()
                            .get(&EntityUri::file(key.as_str()), &BaseSidecars::hash(text))
                            .await
                            .expect("read the base");
                        prop_assert_eq!(
                            still.as_deref(),
                            Some(text),
                            "the load swept a base of a live row"
                        );
                    }
                }
                prop_assert_eq!(r.being_taken_in, Some(TakenText::NotKnown));
                prop_assert!(r.open_write.is_none());
                let ro: BTreeMap<_, _> = f
                    .read_only
                    .iter()
                    .map(|l| (line(*l), LineMark::ReadOnly))
                    .collect();
                prop_assert_eq!(&r.lines, &ro);
                prop_assert_eq!(r.refusal.is_some(), f.refusal);
                prop_assert_eq!(&r.owes, &BTreeSet::from([Owed::Rows, Owed::Images]));
            }
            prop_assert_eq!(
                found.files.len(),
                last.values().filter(|f| f.page.is_some()).count()
            );

            // A mark of a file of the version before changes nothing it loads.
            let mut model = found.clone();
            let no_write = again.open_write.is_none();
            let changes = [
                RecordChange::Mark {
                    file: key(1),
                    text: TakenText::NotKnown,
                },
                RecordChange::Mark {
                    file: key(2),
                    text: TakenText::NotKnown,
                },
                RecordChange::Record(Arc::new(again)),
            ];
            changes.iter().for_each(|c| model.apply(c));
            rig.store()
                .save(&changes)
                .await
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            if no_write {
                let left = rig
                    .bases()
                    .intents(&[EntityUri::file(KEYS[0])])
                    .await
                    .expect("read the intents");
                prop_assert!(left.is_empty(), "the old intent stays: {left:?}");
            }
            let left = rig
                .handle()
                .query_positional(
                    "SELECT id FROM file WHERE (ingest_refusal IS NOT NULL \
                     OR exchange_inode IS NOT NULL) AND id = ?",
                    vec![turso::Value::Text(EntityUri::file(KEYS[0]).to_string())],
                )
                .await
                .expect("read the old columns");
            prop_assert!(left.is_empty(), "an old column stays: {left:?}");
            if last.get(&0).is_some_and(|f| f.refusal) {
                OLD_ENDS[4].fetch_add(1, Ordering::Relaxed);
            }
            rig.reopen().await;
            prop_assert_eq!(load(&rig).await?, model);
            OLD_ENDS[3].fetch_add(1, Ordering::Relaxed);
            Ok(())
        })
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&OLD_NAMES, &OLD_ENDS);
}

// ---- parts that cannot be read ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    BaseOtherBytes,
    BaseMissing,
    /// The disk does not give the text, which is there.
    BaseUnreadable,
    /// The save stopped after its commit, so the base has only its copy.
    BaseCopyMissing,
    IntentOtherBytes,
    /// The text that an open write takes off the page.
    ExpectMissing,
    FileRowPage,
    /// The version before took the page away.
    FileRowWithoutPage,
    FileRowName,
    FileRowReadOnly,
    /// The copy and the record at once.
    FileRowReadOnlyAndSyncRow,
    FileRowGone,
    /// A rebuild of the database: no `file` row is left.
    FileRowsGone,
    SyncRow,
    SyncRowName,
    SyncRowWithoutFileRow,
    /// Good JSON with a page that no `file` row can name.
    SyncRowPage,
    SyncRowPageWithoutFileRow,
    /// The version before renamed the file.
    PageAtOtherFile,
    /// Two `file` rows name one page.
    PageOfTwoFiles,
    /// The version before removed the bases that no `file` row has.
    OlderVersionSwept,
    /// The version before wrote its own base, or none, and knows no other row.
    OlderVersionWrote,
    /// The own place of the base or of the new text could not be written after
    /// the commit.
    PlaceTaken,
    SlotRow,
    SlotRowName,
    SlotRowWithoutFile,
    /// The slot file is gone too.
    SlotRowAlone,
    SlotOldMissing,
    SlotOldUnreadable,
    SlotWithoutFile,
    NoFileRow,
    NoFileRowName,
    NoFileBaseUnreadable,
    /// The text of the mark is not there, or is no hash.
    MarkText,
}

const DAMAGES: [Damage; 34] = [
    Damage::BaseOtherBytes,
    Damage::BaseMissing,
    Damage::BaseCopyMissing,
    Damage::IntentOtherBytes,
    Damage::ExpectMissing,
    Damage::FileRowPage,
    Damage::FileRowName,
    Damage::FileRowReadOnly,
    Damage::SyncRow,
    Damage::OlderVersionWrote,
    Damage::PlaceTaken,
    Damage::FileRowGone,
    Damage::BaseUnreadable,
    Damage::FileRowWithoutPage,
    Damage::FileRowsGone,
    Damage::SyncRowName,
    Damage::SyncRowWithoutFileRow,
    Damage::PageAtOtherFile,
    Damage::PageOfTwoFiles,
    Damage::OlderVersionSwept,
    Damage::SlotRow,
    Damage::SlotRowName,
    Damage::SlotOldUnreadable,
    Damage::NoFileRowName,
    Damage::NoFileBaseUnreadable,
    Damage::SlotRowAlone,
    Damage::FileRowReadOnlyAndSyncRow,
    Damage::SyncRowPage,
    Damage::SyncRowPageWithoutFileRow,
    Damage::SlotRowWithoutFile,
    Damage::SlotOldMissing,
    Damage::SlotWithoutFile,
    Damage::NoFileRow,
    Damage::MarkText,
];

impl Damage {
    /// The rows that the first load tells, and removes, because no record
    /// stands for them.
    fn rows_told(self) -> usize {
        usize::from(matches!(
            self,
            Self::FileRowPage
                | Self::FileRowName
                | Self::SyncRowName
                | Self::SyncRowWithoutFileRow
                | Self::SyncRowPageWithoutFileRow
                | Self::PageOfTwoFiles
                | Self::SlotRow
                | Self::SlotRowAlone
                | Self::SlotRowName
                | Self::SlotRowWithoutFile
                | Self::NoFileRow
                | Self::NoFileRowName
        ))
    }

    fn of_the_slot(self) -> bool {
        matches!(
            self,
            Self::SlotRow
                | Self::SlotRowAlone
                | Self::SlotRowName
                | Self::SlotRowWithoutFile
                | Self::SlotOldMissing
                | Self::SlotOldUnreadable
                | Self::SlotWithoutFile
        )
    }

    /// The row has a wrong name, so a new row does not replace it.
    fn row_stays_beside_a_new_one(self) -> bool {
        matches!(
            self,
            Self::SyncRowName | Self::SlotRowName | Self::NoFileRowName
        )
    }
}

/// What the core saves after the damage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    Mark,
    /// What has no known base: the records with one more field, the others as
    /// they are.
    Again,
    Whole,
}

static DAMAGE_ENDS: [AtomicU64; 34] = [const { AtomicU64::new(0) }; 34];
static AFTER_ENDS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
const AFTER_NAMES: [&str; 12] = [
    "marks after a load that found the damage",
    "marks before a load",
    "whole records after a load that found the damage",
    "whole records before a load",
    "rows that no record stands for",
    "lost slots of a damaged row",
    "records saved again without a known base",
    "texts that go after a record with a base",
    "slots and pages without a file saved again without a known base",
    "texts of them that go after a known base",
    "lost slots of a damaged row at the second load",
    "two damages at once",
];

/// The user's text and Holon's text of the open write of the victim. Each text
/// of the test has a word of its own, so that a lost one is seen.
const TAKEN_OFF: &str = "* the text of the user\n";
const PUT_ON: &str = "* the text of Holon\n";
const OF_THE_VERSION_BEFORE: &str = "* the text of the version before\n";
/// A file that only the version before knows; its key comes before the others.
const OTHER_FILE: &str = "0.org";

fn with_word(text: &mut Arc<str>, word: &str) {
    *text = format!("{text}* {word}\n").into();
}

fn base_with_word(base: &mut Base, word: &str) {
    if let Base::Known { text, .. } = base {
        with_word(text, word);
    }
}

fn record_with_words(mut r: FileRecord) -> FileRecord {
    let file = r.file.as_str().to_string();
    base_with_word(&mut r.base, &format!("base of {file}"));
    let (off, on) = (format!("off {file}"), format!("on {file}"));
    match r.open_write.as_mut().map(|w| &mut w.change) {
        Some(FileChange::New { text, .. }) => with_word(text, &on),
        Some(FileChange::Exchange { expect, text, .. }) => {
            with_word(&mut expect.text, &off);
            with_word(text, &on);
        }
        Some(FileChange::Remove { expect, .. }) => with_word(&mut expect.text, &off),
        None => {}
    }
    r
}

fn text_of(base: &Base) -> Option<String> {
    match base {
        Base::Known { text, .. } => Some(text.to_string()),
        Base::None | Base::NotKnown(_) => None,
    }
}

fn texts_of(r: &FileRecord) -> BTreeSet<String> {
    let of_write: Vec<&Arc<str>> = match r.open_write.as_ref().map(|w| &w.change) {
        Some(FileChange::New { text, .. }) => vec![text],
        Some(FileChange::Exchange { expect, text, .. }) => vec![&expect.text, text],
        Some(FileChange::Remove { expect, .. }) => vec![&expect.text],
        None => Vec::new(),
    };
    let of_write = of_write.into_iter().map(|t| t.to_string());
    of_write.chain(text_of(&r.base)).collect()
}

/// The begin of `text`, which can end in the middle of a letter, or other
/// bytes.
fn not_whole(text: &str, how: usize) -> &[u8] {
    if how == 0 || text.is_empty() {
        b"other bytes"
    } else {
        &text.as_bytes()[..text.len() - how]
    }
}

/// The copy of `text` in the bases: not the place of a base or of an open
/// write.
fn copy_file(rig: &Rig, text: &str) -> Option<PathBuf> {
    let places: Vec<_> = KEYS
        .iter()
        .flat_map(|k| [base_file(rig, k, false), base_file(rig, k, true)])
        .collect();
    let mut copies = files_in_the_bases(rig)
        .into_iter()
        .filter(|(path, bytes)| !places.contains(path) && bytes == text.as_bytes());
    let copy = copies.next().map(|(path, _)| path);
    assert!(copies.next().is_none(), "two copies of {text:?}");
    copy
}

fn files_in_the_bases(rig: &Rig) -> Vec<(PathBuf, Vec<u8>)> {
    // The first text makes the folder.
    if !bases_dir(rig).exists() {
        return Vec::new();
    }
    std::fs::read_dir(bases_dir(rig))
        .expect("list the bases")
        .map(|e| {
            let path = e.expect("entry").path();
            let bytes = std::fs::read(&path).expect("read a base");
            (path, bytes)
        })
        .collect()
}

fn texts_on_disk(rig: &Rig) -> BTreeSet<String> {
    files_in_the_bases(rig)
        .into_iter()
        .map(|(_, bytes)| String::from_utf8_lossy(&bytes).into_owned())
        .collect()
}

fn bases_dir(rig: &Rig) -> std::path::PathBuf {
    rig.vault.path().join(".holon").join("bases")
}

/// The slots and the pages without a file whose base is not known.
fn without_a_base(m: &Model) -> Vec<RecordChange> {
    let slots = m
        .slots
        .values()
        .filter(|s| matches!(s.old, Base::NotKnown(_)));
    let no_file = m
        .no_file
        .values()
        .filter(|n| matches!(n.base, Base::NotKnown(_)));
    slots
        .cloned()
        .map(RecordChange::Slot)
        .chain(no_file.cloned().map(RecordChange::NoFile))
        .collect()
}

/// The place of the base or of the open write of a file.
fn base_file(rig: &Rig, row: &str, intent: bool) -> std::path::PathBuf {
    let name = BaseSidecars::hash(&EntityUri::file(row).to_string());
    bases_dir(rig).join(if intent {
        format!("{name}.intent")
    } else {
        name
    })
}

/// Records of all files, a slot and a page without a file are saved; one part
/// of them is damaged on the disk. The others load as they were saved; the
/// damaged file is "not known", with the read-only lines that a row still
/// names, or has no record, both of which delete no line. In half of the cases
/// a row of another owner is damaged too.
/// A row that no record stands for is told by one load, and its texts can go at
/// the next one. Its slot is lost at each load while the slot file is there. No
/// other text goes before a known base comes: not with a mark,
/// and not with a save of what has no known base. A lost `file` row takes
/// nothing away. A whole record ends the damage.
#[test]
fn a_damaged_part_stops_only_its_own_file() {
    let rt = runtime();
    let config = Config {
        cases: cases(1536),
        failure_persistence: None,
        ..Config::default()
    };
    let draw = || {
        (
            (0..DAMAGES.len()).prop_map(|i| DAMAGES[i]),
            (record(0), record(1), record(2)),
            slot_row(),
            no_file(),
            shown(),
            text(),
            0usize..3,
            (
                prop_oneof![Just(After::Mark), Just(After::Again), Just(After::Whole)],
                any::<bool>(),
                any::<bool>(),
            ),
        )
    };
    let result = run_side_by_side(
        config,
        draw,
        |(damage, (r0, r1, r2), slot, no_file, base, slot_text, how, (after, load_first, two))| {
            rt.block_on(async {
                let mut rig = Rig::new().await;
                let victim = 0;
                let k = key(victim);
                let mut r0 = record_with_words(r0);
                let (r1, r2) = (record_with_words(r1), record_with_words(r2));
                let mut base = base;
                with_word(&mut base.text, "base of the victim");
                // The damage needs the part that it damages.
                match damage {
                    Damage::BaseOtherBytes
                    | Damage::BaseMissing
                    | Damage::BaseUnreadable
                    | Damage::BaseCopyMissing => {
                        r0.base = Base::Known {
                            text: base.text.clone(),
                            stamp: Some(base.stamp),
                        };
                        // A copy of the expected text would still give the
                        // base.
                        r0.open_write = None;
                    }
                    Damage::IntentOtherBytes
                    | Damage::ExpectMissing
                    | Damage::FileRowPage
                    | Damage::FileRowWithoutPage
                    | Damage::FileRowName
                    | Damage::FileRowReadOnly
                    | Damage::FileRowReadOnlyAndSyncRow
                    | Damage::SyncRowPage
                    | Damage::SyncRowPageWithoutFileRow
                    | Damage::FileRowGone
                    | Damage::FileRowsGone
                    | Damage::SyncRow
                    | Damage::SyncRowName
                    | Damage::SyncRowWithoutFileRow
                    | Damage::PageAtOtherFile
                    | Damage::PageOfTwoFiles
                    | Damage::OlderVersionSwept
                    | Damage::OlderVersionWrote
                    | Damage::PlaceTaken => {
                        if how > 0
                            || matches!(damage, Damage::OlderVersionWrote | Damage::PlaceTaken)
                        {
                            r0.base = Base::Known {
                                text: base.text.clone(),
                                stamp: Some(base.stamp),
                            };
                        }
                        r0.open_write = Some(OpenWrite {
                            change: FileChange::Exchange {
                                path: k.clone(),
                                expect: Shown {
                                    text: Arc::from(TAKEN_OFF),
                                    stamp: base.stamp,
                                },
                                text: Arc::from(PUT_ON),
                            },
                            lines: BTreeSet::new(),
                            slot: SlotName(SLOTS[0].to_string()),
                        })
                    }
                    Damage::MarkText => {
                        r0.being_taken_in = Some(TakenText::Known(TextHash::of(PUT_ON)));
                    }
                    _ => {}
                }
                // The row of the version before has a base, the record none.
                let other_has_the_page = damage == Damage::PageOfTwoFiles && how == 1;
                if other_has_the_page {
                    r0.base = Base::None;
                }
                let two_slot = two && !damage.of_the_slot();
                let two_no_file =
                    two && damage.of_the_slot() && damage != Damage::SlotRowWithoutFile;
                let mut slot = slot;
                if matches!(damage, Damage::SlotOldMissing | Damage::SlotOldUnreadable) {
                    slot.old = Base::Known {
                        text: slot_text.clone(),
                        stamp: None,
                    };
                }
                base_with_word(&mut slot.old, "old of the slot");
                let mut no_file = no_file;
                if damage == Damage::NoFileBaseUnreadable {
                    no_file.base = Base::Known {
                        text: slot_text,
                        stamp: None,
                    };
                }
                base_with_word(&mut no_file.base, "base without a file");
                let r0_page = r0.page.clone();
                let mut whole = vec![
                    RecordChange::Record(Arc::new(r0)),
                    RecordChange::Record(Arc::new(r1)),
                    RecordChange::Record(Arc::new(r2)),
                    RecordChange::Slot(slot.clone()),
                    RecordChange::NoFile(no_file.clone()),
                ];
                let mut model = Model::default();
                whole.iter().for_each(|c| model.apply(c));
                if damage == Damage::BaseCopyMissing {
                    ended(rig.store().save(&whole[1..]).await)?;
                    // One text, the commit, then the base.
                    rig.store().stop_before_step(Some(2));
                    let stopped = rig.store().save(&whole[..1]).await;
                    prop_assert!(stopped.is_err(), "the save has no step after its commit");
                } else if damage == Damage::PlaceTaken {
                    ended(rig.store().save(&whole[1..]).await)?;
                    let place = base_file(&rig, KEYS[victim], how == 0);
                    std::fs::create_dir_all(place.join("x")).expect("take the place");
                    ended(rig.store().save(&whole[..1]).await)?;
                    std::fs::remove_dir_all(place).expect("free the place");
                } else {
                    ended(rig.store().save(&whole).await)?;
                }
                let mut gone_file = BTreeSet::new();
                if matches!(damage, Damage::SlotWithoutFile | Damage::SlotRowWithoutFile) {
                    gone_file = texts_of(&model.files[&slot.file]);
                    let end = RecordChange::End(slot.file.clone());
                    ended(rig.store().save(std::slice::from_ref(&end)).await)?;
                    model.apply(&end);
                }
                let slot_path = rig.vault.path().join(&slot.name.0);
                std::fs::create_dir_all(slot_path.parent().expect("a folder"))
                    .expect("make the slot folder");
                if damage != Damage::SlotRowAlone {
                    std::fs::write(&slot_path, "* came off\n").expect("write the slot");
                }
                rig.reopen().await;

                let id = EntityUri::file(KEYS[victim]).to_string();
                // Text that cannot be parsed, or no text.
                let bad = |text: &str| {
                    if how == 0 {
                        "X'00'".to_string()
                    } else {
                        format!("'{text}'")
                    }
                };
                // The same, or a row without the number of its version.
                let bad_json = |col: &str, text: &str| match how {
                    2 => format!("replace({col}, '\"v\":', '\"w\":')"),
                    _ => bad(text),
                };
                let bad_page = "UPDATE file_sync SET record = \
                                replace(record, ?, '\"page\":\"block:\"') WHERE id = ?";
                let mut also = Vec::new();
                let do_not_read = |path| *rig.fs.no_read.lock().expect("no_read") = Some(path);
                let on_victim = |s: String| (s, vec![turso::Value::Text(id.clone())]);
                let everywhere = |s: String| (s, Vec::new());
                let sql = match damage {
                    Damage::BaseOtherBytes => {
                        std::fs::write(
                            base_file(&rig, KEYS[victim], false),
                            not_whole(&base.text, how),
                        )
                        .expect("damage the base");
                        None
                    }
                    Damage::BaseMissing => {
                        std::fs::remove_file(base_file(&rig, KEYS[victim], false))
                            .expect("remove the base");
                        None
                    }
                    Damage::BaseCopyMissing => {
                        std::fs::remove_file(copy_file(&rig, &base.text).expect("a copy"))
                            .expect("remove the copy of the base");
                        None
                    }
                    Damage::IntentOtherBytes => {
                        // A record without a known base still has its copy.
                        if let Some(copy) = copy_file(&rig, PUT_ON) {
                            std::fs::remove_file(copy).expect("remove the copy");
                        }
                        std::fs::write(base_file(&rig, KEYS[victim], true), not_whole(PUT_ON, how))
                            .expect("damage the intent");
                        None
                    }
                    Damage::ExpectMissing => {
                        let copy = copy_file(&rig, TAKEN_OFF).expect("a copy");
                        if how == 0 {
                            std::fs::remove_file(copy).expect("remove the expected text");
                        } else {
                            std::fs::write(copy, not_whole(TAKEN_OFF, how))
                                .expect("cut the expected text");
                        }
                        None
                    }
                    Damage::SlotOldMissing => {
                        let old = text_of(&slot.old).expect("a known text");
                        std::fs::remove_file(copy_file(&rig, &old).expect("a copy"))
                            .expect("remove the old text of the slot");
                        None
                    }
                    Damage::BaseUnreadable => {
                        do_not_read(base_file(&rig, KEYS[victim], false));
                        None
                    }
                    Damage::SlotOldUnreadable | Damage::NoFileBaseUnreadable => {
                        let base = if damage == Damage::SlotOldUnreadable {
                            &slot.old
                        } else {
                            &no_file.base
                        };
                        let text = text_of(base).expect("a known text");
                        do_not_read(copy_file(&rig, &text).expect("a copy"));
                        None
                    }
                    Damage::SlotWithoutFile | Damage::PlaceTaken | Damage::OlderVersionSwept => {
                        None
                    }
                    Damage::PageAtOtherFile | Damage::PageOfTwoFiles => {
                        let hash = if how == 0 {
                            String::new()
                        } else {
                            rig.bases()
                                .put(&EntityUri::file(OTHER_FILE), OF_THE_VERSION_BEFORE)
                                .await
                                .expect("the base of the version before")
                        };
                        let document = holon_filesystem::File::document_id_text(&r0_page)
                            .expect("document id");
                        rig.handle()
                            .transaction(vec![(
                                "INSERT INTO file (id, name, parent_id, document_id, base_hash) \
                                 VALUES (?, ?, '.', ?, ?)"
                                    .to_string(),
                                vec![
                                    turso::Value::Text(EntityUri::file(OTHER_FILE).to_string()),
                                    turso::Value::Text(OTHER_FILE.to_string()),
                                    turso::Value::Text(document),
                                    turso::Value::Text(hash),
                                ],
                            )])
                            .await
                            .expect("the row of the other file");
                        (damage == Damage::PageAtOtherFile)
                            .then(|| on_victim("DELETE FROM file WHERE id = ?".to_string()))
                    }
                    Damage::OlderVersionWrote => {
                        let hash = if how == 0 {
                            String::new()
                        } else {
                            rig.bases()
                                .put(&EntityUri::file(KEYS[victim]), OF_THE_VERSION_BEFORE)
                                .await
                                .expect("the base of the version before")
                        };
                        Some(on_victim(format!(
                            "UPDATE file SET base_hash = '{hash}' WHERE id = ?"
                        )))
                    }
                    Damage::FileRowPage => Some(on_victim(format!(
                        "UPDATE file SET document_id = {} WHERE id = ?",
                        bad("x:")
                    ))),
                    Damage::FileRowWithoutPage => Some(on_victim(
                        "UPDATE file SET document_id = NULL WHERE id = ?".to_string(),
                    )),
                    Damage::FileRowName => Some(on_victim(format!(
                        "UPDATE file SET name = {} WHERE id = ?",
                        bad("z.org")
                    ))),
                    Damage::FileRowReadOnly => Some(on_victim(format!(
                        "UPDATE file SET read_only_blocks = {} WHERE id = ?",
                        bad("[1")
                    ))),
                    Damage::FileRowGone => {
                        Some(on_victim("DELETE FROM file WHERE id = ?".to_string()))
                    }
                    Damage::FileRowsGone => {
                        empty_the_file_table(&rig).await;
                        None
                    }
                    Damage::SyncRowPage | Damage::SyncRowPageWithoutFileRow => {
                        if damage == Damage::SyncRowPageWithoutFileRow {
                            empty_the_file_table(&rig).await;
                        }
                        Some((
                            bad_page.to_string(),
                            vec![
                                turso::Value::Text(format!("\"page\":\"{r0_page}\"")),
                                turso::Value::Text(id.clone()),
                            ],
                        ))
                    }
                    Damage::SyncRow
                    | Damage::SyncRowWithoutFileRow
                    | Damage::FileRowReadOnlyAndSyncRow => {
                        if damage == Damage::FileRowReadOnlyAndSyncRow {
                            also.push(on_victim(format!(
                                "UPDATE file SET read_only_blocks = {} WHERE id = ?",
                                bad("[1")
                            )));
                        }
                        if damage == Damage::SyncRowWithoutFileRow {
                            empty_the_file_table(&rig).await;
                        }
                        Some(on_victim(format!(
                            "UPDATE file_sync SET record = {} WHERE id = ?",
                            bad_json("record", "{\"store\":")
                        )))
                    }
                    Damage::MarkText => {
                        let TextHash(bytes) = TextHash::of(PUT_ON);
                        let hash: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                        let saved = format!("\"being_taken_in\":{{\"Known\":\"{hash}\"}},");
                        let left = match how {
                            0 => saved.replace(&hash, &hash[..62]),
                            1 => String::new(),
                            _ => "\"being_taken_in\":\"Known\",".to_string(),
                        };
                        Some((
                            "UPDATE file_sync SET record = replace(record, ?, ?) WHERE id = ?"
                                .to_string(),
                            vec![
                                turso::Value::Text(saved),
                                turso::Value::Text(left),
                                turso::Value::Text(id.clone()),
                            ],
                        ))
                    }
                    Damage::SyncRowName => Some(on_victim(format!(
                        "UPDATE file_sync SET id = {} WHERE id = ?",
                        bad("z:")
                    ))),
                    Damage::SlotRowName => Some(everywhere(format!(
                        "UPDATE file_slot SET name = {}",
                        bad("x")
                    ))),
                    Damage::NoFileRowName => Some(everywhere(format!(
                        "UPDATE file_no_file SET page = {}",
                        bad("")
                    ))),
                    Damage::SlotRow | Damage::SlotRowAlone | Damage::SlotRowWithoutFile => {
                        Some(everywhere(format!(
                            "UPDATE file_slot SET row = {}",
                            bad_json("row", "no json")
                        )))
                    }
                    Damage::NoFileRow => Some(everywhere(format!(
                        "UPDATE file_no_file SET row = {}",
                        bad_json("row", "{}")
                    ))),
                };
                also.extend(sql);
                if two_slot {
                    let sql = format!("UPDATE file_slot SET row = {}", bad("no json"));
                    also.push(everywhere(sql));
                }
                if two_no_file {
                    let sql = format!("UPDATE file_no_file SET row = {}", bad("{}"));
                    also.push(everywhere(sql));
                }
                let twice = two_slot || two_no_file;
                AFTER_ENDS[11].fetch_add(u64::from(twice), Ordering::Relaxed);
                let rows_told = damage.rows_told() + usize::from(twice);
                if !also.is_empty() {
                    rig.handle().transaction(also).await.expect("damage");
                }
                DAMAGE_ENDS[DAMAGES.iter().position(|d| *d == damage).expect("a damage")]
                    .fetch_add(1, Ordering::Relaxed);

                let before = texts_on_disk(&rig);
                if damage == Damage::OlderVersionSwept {
                    let live: Vec<_> = KEYS.iter().map(|k| EntityUri::file(k)).collect();
                    rig.bases().sweep(&live).await.expect("the sweep");
                }
                // After this many loads.
                let no_text_went = |rig: &Rig, loads: usize| {
                    let of_victim = || texts_of(&model.files[&k]);
                    let of_slot = || text_of(&slot.old).into_iter();
                    let mut may_go = match damage {
                        Damage::SlotWithoutFile => gone_file.clone(),
                        Damage::PageAtOtherFile => of_victim(),
                        _ if loads < 2 => BTreeSet::new(),
                        Damage::SyncRowName
                        | Damage::SyncRowWithoutFileRow
                        | Damage::SyncRowPageWithoutFileRow => of_victim(),
                        Damage::PageOfTwoFiles if other_has_the_page => of_victim(),
                        Damage::PageOfTwoFiles => {
                            BTreeSet::from([OF_THE_VERSION_BEFORE.to_string()])
                        }
                        Damage::SlotRow | Damage::SlotRowAlone | Damage::SlotRowName => {
                            of_slot().collect()
                        }
                        Damage::SlotRowWithoutFile => {
                            gone_file.iter().cloned().chain(of_slot()).collect()
                        }
                        Damage::NoFileRow | Damage::NoFileRowName => {
                            text_of(&no_file.base).into_iter().collect()
                        }
                        _ => BTreeSet::new(),
                    };
                    if loads > 1 && two_slot {
                        may_go.extend(of_slot());
                    }
                    if loads > 1 && two_no_file {
                        may_go.extend(text_of(&no_file.base));
                    }
                    may_go.extend(texts_on_disk(rig));
                    let gone: Vec<_> = before.difference(&may_go).collect();
                    prop_assert!(gone.is_empty(), "{damage:?}: texts that went: {gone:?}");
                    Ok(())
                };

                // What the damage leaves; the reason is the one of the load.
                let left = |found: &Model| -> Result<Model, TestCaseError> {
                    let mut expect = model.clone();
                    if two_slot {
                        expect.slots.remove(&slot.name);
                    }
                    if two_no_file {
                        expect.no_file.remove(&no_file.page);
                    }
                    let why = |base: Option<&Base>| match base {
                        Some(Base::NotKnown(r)) if !r.0.is_empty() => Ok(base.unwrap().clone()),
                        other => Err(TestCaseError::fail(format!("{damage:?}: base {other:?}"))),
                    };
                    let base_of = |k: &FileKey| why(found.files.get(k).map(|r| &r.base));
                    let of_the_version_before = |k: &FileKey, page: &PageId| FileRecord {
                        file: k.clone(),
                        page: page.clone(),
                        base: Base::None,
                        store: None,
                        format: None,
                        being_taken_in: Some(TakenText::NotKnown),
                        open_write: None,
                        lines: BTreeMap::new(),
                        new_ids: Vec::new(),
                        refusal: None,
                        waits: Vec::new(),
                        owes: BTreeSet::from([Owed::Rows, Owed::Images]),
                    };
                    let base_before = if how == 0 {
                        Base::None
                    } else {
                        Base::Known {
                            text: Arc::from(OF_THE_VERSION_BEFORE),
                            stamp: None,
                        }
                    };
                    match damage {
                        Damage::BaseOtherBytes
                        | Damage::BaseMissing
                        | Damage::BaseUnreadable
                        | Damage::BaseCopyMissing => {
                            expect.files.get_mut(&k).expect("r0").base = base_of(&k)?;
                        }
                        Damage::IntentOtherBytes | Damage::ExpectMissing => {
                            let e = expect.files.get_mut(&k).expect("r0");
                            e.base = base_of(&k)?;
                            e.open_write = None;
                            e.being_taken_in = Some(TakenText::NotKnown);
                        }
                        Damage::MarkText => {
                            expect.files.get_mut(&k).expect("r0").being_taken_in =
                                Some(TakenText::NotKnown);
                        }
                        Damage::SyncRowWithoutFileRow | Damage::SyncRowPageWithoutFileRow => {
                            expect.files.remove(&k);
                        }
                        Damage::PageOfTwoFiles if !other_has_the_page => {}
                        Damage::PageAtOtherFile | Damage::PageOfTwoFiles => {
                            expect.files.remove(&k);
                            let other = FileKey::parse(OTHER_FILE).expect("a key");
                            let mut r = of_the_version_before(&other, &r0_page);
                            r.base = base_before;
                            expect.files.insert(other, r);
                        }
                        Damage::FileRowReadOnlyAndSyncRow
                        | Damage::FileRowWithoutPage
                        | Damage::SyncRow
                        | Damage::SyncRowPage
                        | Damage::SyncRowName
                        | Damage::OlderVersionWrote => {
                            let e = expect.files.get_mut(&k).expect("r0");
                            let mut r = of_the_version_before(&k, &r0_page);
                            r.base = match (damage, &e.base) {
                                (
                                    Damage::FileRowReadOnlyAndSyncRow
                                    | Damage::SyncRow
                                    | Damage::SyncRowPage,
                                    _,
                                ) => base_of(&k)?,
                                (Damage::OlderVersionWrote, _) => base_before,
                                (_, Base::Known { text, .. }) => Base::Known {
                                    text: text.clone(),
                                    stamp: None,
                                },
                                _ => Base::None,
                            };
                            if damage != Damage::FileRowReadOnlyAndSyncRow {
                                r.lines = std::mem::take(&mut e.lines);
                                r.lines.retain(|_, m| matches!(m, LineMark::ReadOnly));
                            }
                            *e = r;
                        }
                        Damage::SlotRow
                        | Damage::SlotRowAlone
                        | Damage::SlotRowName
                        | Damage::SlotRowWithoutFile => {
                            expect.slots.remove(&slot.name);
                        }
                        Damage::SlotOldMissing | Damage::SlotOldUnreadable => {
                            expect.slots.get_mut(&slot.name).expect("slot").old =
                                why(found.slots.get(&slot.name).map(|s| &s.old))?;
                        }
                        Damage::NoFileBaseUnreadable => {
                            expect.no_file.get_mut(&no_file.page).expect("no file").base =
                                why(found.no_file.get(&no_file.page).map(|n| &n.base))?;
                        }
                        Damage::FileRowPage
                        | Damage::FileRowName
                        | Damage::FileRowGone
                        | Damage::FileRowsGone
                        | Damage::FileRowReadOnly
                        | Damage::OlderVersionSwept
                        | Damage::SlotWithoutFile
                        | Damage::PlaceTaken => {}
                        Damage::NoFileRow | Damage::NoFileRowName => {
                            expect.no_file.remove(&no_file.page);
                        }
                    }
                    Ok(expect)
                };
                let lost_slot = |expect: &Model| {
                    let named = expect.slots.contains_key(&slot.name)
                        || expect
                            .files
                            .values()
                            .any(|f| f.open_write.as_ref().is_some_and(|w| w.slot == slot.name));
                    if named || damage == Damage::SlotRowAlone {
                        Vec::new()
                    } else {
                        vec![slot.name.clone()]
                    }
                };
                let load = async |rig: &Rig| {
                    rig.store()
                        .load()
                        .await
                        .map_err(|e| TestCaseError::fail(format!("the load stopped: {e}")))
                };

                if load_first {
                    let loaded = load(&rig).await?;
                    let told = rows_told;
                    prop_assert_eq!(loaded.damaged.len(), told, "{:?}", loaded.damaged);
                    AFTER_ENDS[4].fetch_add(loaded.damaged.len() as u64, Ordering::Relaxed);
                    let lost = loaded.lost_slots.clone();
                    let found = Model::of(loaded);
                    let expect = left(&found)?;
                    prop_assert_eq!(&lost, &lost_slot(&expect));
                    AFTER_ENDS[5].fetch_add(lost.len() as u64, Ordering::Relaxed);
                    prop_assert_eq!(found, expect);
                    no_text_went(&rig, 1)?;
                }
                if after != After::Again {
                    AFTER_ENDS[usize::from(after == After::Whole) * 2 + usize::from(!load_first)]
                        .fetch_add(1, Ordering::Relaxed);
                }
                if after == After::Mark {
                    let mark = RecordChange::Mark {
                        file: k.clone(),
                        text: TakenText::Known(TextHash::of(PUT_ON)),
                    };
                    ended(rig.store().save(std::slice::from_ref(&mark)).await)?;
                    rig.reopen().await;
                    let loaded = load(&rig).await?;
                    let loads = 1 + usize::from(load_first);
                    let told = if load_first { 0 } else { rows_told };
                    prop_assert_eq!(loaded.damaged.len(), told, "{:?}", loaded.damaged);
                    let lost = loaded.lost_slots.clone();
                    let found = Model::of(loaded);
                    let mut expect = left(&found)?;
                    prop_assert_eq!(&lost, &lost_slot(&expect));
                    AFTER_ENDS[10].fetch_add(
                        if loads == 2 { lost.len() as u64 } else { 0 },
                        Ordering::Relaxed,
                    );
                    // A mark repairs no record that lost a part: which text the
                    // store holds is still not known.
                    let stays_not_known = matches!(
                        damage,
                        Damage::IntentOtherBytes
                            | Damage::ExpectMissing
                            | Damage::FileRowReadOnlyAndSyncRow
                            | Damage::FileRowWithoutPage
                            | Damage::SyncRow
                            | Damage::SyncRowPage
                            | Damage::SyncRowName
                            | Damage::OlderVersionWrote
                    );
                    if !stays_not_known {
                        expect.apply(&mark);
                    }
                    prop_assert_eq!(&found, &expect);
                    no_text_went(&rig, loads)?;
                    let loaded = load(&rig).await?;
                    prop_assert!(loaded.damaged.is_empty(), "{:?}", loaded.damaged);
                    prop_assert_eq!(&loaded.lost_slots, &lost_slot(&expect));
                    prop_assert_eq!(Model::of(loaded), expect);
                    no_text_went(&rig, loads + 1)?;
                } else if after == After::Again {
                    let not_known = |m: &Model| -> Vec<FileRecord> {
                        let files = m.files.values();
                        files
                            .filter(|r| matches!(r.base, Base::NotKnown(_)))
                            .cloned()
                            .collect()
                    };
                    let mut expect = Model::of(load(&rig).await?);
                    let again: Vec<_> = not_known(&expect)
                        .into_iter()
                        .map(|mut r| {
                            r.refusal = Some(Refusal {
                                cause: Cause::Emptied,
                                saw: None,
                                page: None,
                            });
                            RecordChange::Record(Arc::new(r))
                        })
                        .collect();
                    AFTER_ENDS[6].fetch_add(again.len() as u64, Ordering::Relaxed);
                    let others = without_a_base(&expect);
                    AFTER_ENDS[8].fetch_add(others.len() as u64, Ordering::Relaxed);
                    let again: Vec<_> = again.into_iter().chain(others).collect();
                    ended(rig.store().save(&again).await)?;
                    again.iter().for_each(|c| expect.apply(c));
                    rig.reopen().await;
                    let found = Model::of(load(&rig).await?);
                    prop_assert_eq!(&found, &expect);
                    no_text_went(&rig, 2 + usize::from(load_first))?;

                    let known: Vec<_> = not_known(&found)
                        .into_iter()
                        .map(|mut r| {
                            r.base = Base::Known {
                                text: Arc::from(""),
                                stamp: None,
                            };
                            r.open_write = None;
                            RecordChange::Record(Arc::new(r))
                        })
                        .collect();
                    let of_victim = files_of(&known).contains(&k);
                    let others: Vec<_> = without_a_base(&found)
                        .into_iter()
                        .map(|mut c| {
                            let (RecordChange::Slot(SlotRow { old: base, .. })
                            | RecordChange::NoFile(NoFile { base, .. })) = &mut c
                            else {
                                unreachable!("a slot or a page without a file");
                            };
                            *base = Base::None;
                            c
                        })
                        .collect();
                    *rig.fs.no_read.lock().expect("no_read") = None;
                    let known: Vec<_> = known.into_iter().chain(others).collect();
                    ended(rig.store().save(&known).await)?;
                    rig.reopen().await;
                    let loaded = load(&rig).await?;
                    let whole = loaded.damaged.is_empty();
                    if of_victim && whole && not_known(&Model::of(loaded)).is_empty() {
                        let texts = texts_on_disk(&rig);
                        prop_assert!(
                            !texts.contains(TAKEN_OFF) && !texts.contains(PUT_ON),
                            "a text that no row names stays: {texts:?}"
                        );
                        AFTER_ENDS[7].fetch_add(1, Ordering::Relaxed);
                    }
                    let unread = match damage {
                        Damage::SlotOldUnreadable => text_of(&slot.old),
                        Damage::NoFileBaseUnreadable => text_of(&no_file.base),
                        _ => None,
                    };
                    if let Some(text) = unread {
                        let texts = texts_on_disk(&rig);
                        prop_assert!(!texts.contains(&text), "{text:?} stays: {texts:?}");
                        AFTER_ENDS[9].fetch_add(1, Ordering::Relaxed);
                    }
                } else {
                    if damage.row_stays_beside_a_new_one() && !load_first {
                        load(&rig).await?;
                    }
                    if matches!(damage, Damage::PageAtOtherFile | Damage::PageOfTwoFiles) {
                        let other = FileKey::parse(OTHER_FILE).expect("a key");
                        whole.push(RecordChange::End(other));
                    }
                    *rig.fs.no_read.lock().expect("no_read") = None;
                    ended(rig.store().save(&whole).await)?;
                    whole.iter().for_each(|c| model.apply(c));
                    rig.reopen().await;
                    let loaded = load(&rig).await?;
                    prop_assert!(loaded.damaged.is_empty(), "{:?}", loaded.damaged);
                    prop_assert!(loaded.lost_slots.is_empty(), "{:?}", loaded.lost_slots);
                    prop_assert_eq!(Model::of(loaded), model);
                }
                Ok(())
            })
        },
    );
    if let Err(e) = result {
        panic!("{e}");
    }
    let names: Vec<String> = DAMAGES.iter().map(|d| format!("{d:?}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    print_and_check_counts(&names, &DAMAGE_ENDS);
    print_and_check_counts(&AFTER_NAMES, &AFTER_ENDS);
}

// ---- rows of a newer version, and loads that end early ----

/// Each file and folder of the vault but the database, and each row of the
/// record tables.
async fn everything(rig: &Rig) -> (BTreeMap<PathBuf, Vec<u8>>, Vec<String>) {
    let mut files = BTreeMap::new();
    let mut dirs = vec![rig.vault.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("list a folder") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                files.insert(path.clone(), Vec::new());
                dirs.push(path);
            } else if !path.to_string_lossy().contains(".holon-test.db") {
                let bytes = std::fs::read(&path).expect("read a file");
                files.insert(path, bytes);
            }
        }
    }
    let mut rows = Vec::new();
    for (table, cols) in [
        ("file", "id, name, document_id, base_hash, read_only_blocks"),
        ("file_sync", "id, record"),
        ("file_slot", "name, row"),
        ("file_no_file", "page, row"),
    ] {
        let sql = format!("SELECT {cols} FROM {table} ORDER BY 1");
        let found = rig.handle().query_positional(&sql, Vec::new()).await;
        for row in found.expect("read a table") {
            let row: BTreeMap<_, _> = row.into_iter().collect();
            rows.push(format!("{table}: {row:?}"));
        }
    }
    (files, rows)
}

static NEWER_ENDS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const NEWER_NAMES: [&str; 5] = [
    "newer rows of a file",
    "newer rows of a slot",
    "newer rows of a page without a file",
    "newer notes",
    "newer vaults without their state folder",
];

/// A row or a notes file with a higher number than this program knows, also
/// when the rest of it cannot be read: the load and a save are errors that say
/// so, and nothing in the vault or in the tables changes. The version that
/// wrote it then finds all.
#[test]
fn a_newer_version_loses_nothing_to_this_one() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(256),
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (
        (record(0), record(1)),
        slot_row(),
        no_file(),
        prop::collection::vec(note(), 0..3),
        0usize..4,
        (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()),
    );
    let result = runner.run(
        &draw,
        |((r0, r1), slot, no_file, notes, at, (other_shape, damaged, load_first, no_state))| {
            rt.block_on(async {
                let mut rig = Rig::new().await;
                write_files(&rig);
                let changes = [
                    RecordChange::Record(Arc::new(r0)),
                    RecordChange::Record(Arc::new(r1.clone())),
                    RecordChange::Slot(slot),
                    RecordChange::NoFile(no_file),
                    RecordChange::Notes(notes),
                ];
                let mut model = Model::default();
                changes.iter().for_each(|c| model.apply(c));
                ended(rig.store().save(&changes).await)?;
                if !holon_dir(&rig).join("bases").exists() {
                    std::fs::create_dir(holon_dir(&rig).join("bases")).expect("the bases");
                }
                std::fs::write(bases_dir(&rig).join("0".repeat(64)), "* old\n")
                    .expect("a text of no row");
                rig.reopen().await;
                NEWER_ENDS[at].fetch_add(1, Ordering::Relaxed);
                let before = everything(&rig).await;
                let newer = |text: &str| {
                    if other_shape {
                        r#"{"v":2,"line":[]}"#.to_string()
                    } else {
                        text.replacen("\"v\":1", "\"v\":2", 1)
                            .replacen("\"v\": 1", "\"v\": 2", 1)
                    }
                };
                let dir = holon_filesystem::undone_deletions_file::in_org_folder(rig.vault.path());
                let path = holon_filesystem::undone_deletions_file::path(&dir);
                let notes_before = std::fs::read_to_string(&path).expect("the notes");
                let tables = [
                    ("file_sync", "record"),
                    ("file_slot", "row"),
                    ("file_no_file", "row"),
                ];
                let mut sql = Vec::new();
                let mut old = Vec::new();
                for (i, (table, col)) in tables.into_iter().enumerate() {
                    let query = format!("SELECT rowid AS n, {col} FROM {table} ORDER BY 1 LIMIT 1");
                    let rows = rig.handle().query_positional(&query, Vec::new()).await;
                    let row = rows.expect("a row").remove(0);
                    let (Some(Value::Integer(n)), Some(Value::String(text))) =
                        (row.get("n"), row.get(col))
                    else {
                        panic!("a row of {table}: {row:?}");
                    };
                    let new = match (i == at, damaged) {
                        (true, _) => newer(text),
                        (false, true) => "no json".to_string(),
                        (false, false) => continue,
                    };
                    let set = format!("UPDATE {table} SET {col} = ? WHERE rowid = ?");
                    let to = |t: &str| {
                        vec![turso::Value::Text(t.to_string()), turso::Value::Integer(*n)]
                    };
                    sql.push((set.clone(), to(&new)));
                    old.push((set, to(text)));
                }
                rig.handle().transaction(sql).await.expect("write the rows");
                if at == 3 {
                    std::fs::write(&path, newer(&notes_before)).expect("newer notes");
                } else if damaged {
                    std::fs::write(&path, "[{").expect("damaged notes");
                }
                let aside = tempfile::tempdir().expect("a folder beside");
                if no_state {
                    std::fs::rename(holon_dir(&rig), aside.path().join("x")).expect("away");
                    NEWER_ENDS[4].fetch_add(1, Ordering::Relaxed);
                }
                let as_newer = everything(&rig).await;
                if load_first {
                    let e = rig.store().load().await.err().map(|e| e.to_string());
                    let says = e.as_ref().is_some_and(|e| e.contains("newer"));
                    prop_assert!(says, "the load: {e:?}");
                }
                let saved = rig
                    .store()
                    .save(&[RecordChange::Record(Arc::new(r1))])
                    .await;
                prop_assert!(saved.is_err(), "a save beside a newer row");
                let e = rig.store().load().await.err().map(|e| e.to_string());
                let says = e.as_ref().is_some_and(|e| e.contains("newer"));
                prop_assert!(says, "the load: {e:?}");
                prop_assert_eq!(everything(&rig).await, as_newer);

                if no_state {
                    std::fs::rename(aside.path().join("x"), holon_dir(&rig)).expect("back");
                }
                rig.handle()
                    .transaction(old)
                    .await
                    .expect("the rows before");
                std::fs::write(&path, notes_before).expect("the notes before");
                prop_assert_eq!(everything(&rig).await, before);
                prop_assert_eq!(load(&rig).await?, model);
                Ok(())
            })
        },
    );
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&NEWER_NAMES, &NEWER_ENDS);
}

/// How the first load ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The process ends before this step.
    Stop(usize),
    /// The notes cannot be moved.
    NoRename,
    /// The last commit fails.
    NoCommit,
}

const EARLY_ENDS: [End; 6] = [
    End::Stop(0),
    End::Stop(1),
    End::Stop(2),
    End::Stop(3),
    End::NoRename,
    End::NoCommit,
];
static EARLY: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const EARLY_NAMES: [&str; 8] = [
    "stops before the sweep",
    "stops before the lost slots",
    "stops before the notes go aside",
    "stops before the damaged rows go",
    "notes that cannot be moved",
    "last commits that fail",
    "early ends with notes that went aside",
    "early ends with rows that no record stands for",
];

/// A load that ends early, by a stop or by an error between its last steps,
/// takes nothing away that the next load needs: the next one gives the same
/// records and tells each damaged row, and the one after it tells nothing and
/// leaves no text of no row. Only the notice of notes that are aside already is
/// lost.
#[test]
fn a_load_that_ends_early_is_done_again() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(384),
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (
        (record(0), record(1), record(2)),
        slot_row(),
        no_file(),
        (0..EARLY_ENDS.len()).prop_map(|i| EARLY_ENDS[i]),
        (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()),
    );
    let result = runner.run(
        &draw,
        |((r0, r1, r2), slot, no_file, end, (bad_slot, bad_no_file, rebuilt, bad_notes))| {
            rt.block_on(async {
                let mut rig = Rig::new().await;
                write_files(&rig);
                let [r0, r1, r2] = [r0, r1, r2].map(record_with_words);
                let mut model = Model::default();
                let changes = [
                    RecordChange::Record(Arc::new(r0)),
                    RecordChange::Record(Arc::new(r1)),
                    RecordChange::Record(Arc::new(r2)),
                    RecordChange::Slot(slot.clone()),
                    RecordChange::NoFile(no_file.clone()),
                ];
                changes.iter().for_each(|c| model.apply(c));
                ended(rig.store().save(&changes).await)?;
                std::fs::create_dir_all(bases_dir(&rig)).expect("the bases");
                let of_no_row = bases_dir(&rig).join("0".repeat(64));
                std::fs::write(&of_no_row, "* old\n").expect("a text of no row");
                let texts: BTreeSet<String> = model.files.values().flat_map(texts_of).collect();
                let on_disk = texts_on_disk(&rig);
                prop_assert!(texts.is_subset(&on_disk));
                if bad_slot {
                    rig.handle()
                        .transaction(vec![("UPDATE file_slot SET row = 'x'".into(), Vec::new())])
                        .await
                        .expect("damage the slot row");
                    model.slots.clear();
                }
                if bad_no_file {
                    rig.handle()
                        .transaction(vec![(
                            "UPDATE file_no_file SET row = 'x'".into(),
                            Vec::new(),
                        )])
                        .await
                        .expect("damage the no-file row");
                    model.no_file.clear();
                }
                if rebuilt {
                    empty_the_file_table(&rig).await;
                }
                let dir = holon_filesystem::undone_deletions_file::in_org_folder(rig.vault.path());
                let notes = holon_filesystem::undone_deletions_file::path(&dir);
                if bad_notes {
                    std::fs::create_dir_all(&dir).expect("the notes folder");
                    std::fs::write(&notes, "[{").expect("damaged notes");
                }
                rig.reopen().await;

                let rows = usize::from(bad_slot) + usize::from(bad_no_file);
                let at = EARLY_ENDS.iter().position(|e| *e == end).expect("an end");
                EARLY[at].fetch_add(1, Ordering::Relaxed);
                EARLY[7].fetch_add(rows as u64, Ordering::Relaxed);
                match end {
                    End::Stop(n) => {
                        rig.store().stop_before_step(Some(n));
                        let first = rig.store().load().await;
                        prop_assert!(first.is_err(), "a load that stops at {n}: {first:?}");
                    }
                    End::NoRename => {
                        *rig.fs.no_rename.lock().expect("no_rename") = true;
                        let first = rig.store().load().await;
                        *rig.fs.no_rename.lock().expect("no_rename") = false;
                        prop_assert_eq!(first.is_err(), bad_notes, "{:?}", first);
                    }
                    End::NoCommit => {
                        let (reached, at_step) = oneshot::channel();
                        let (go, wait) = oneshot::channel();
                        rig.store().pause_before_step(Pause {
                            before: 3,
                            reached,
                            go: wait,
                        });
                        let mut first = rig.store().load();
                        let early = until_pause(&mut first, at_step).await;
                        prop_assert!(early.is_none(), "the load has no step 3");
                        let rename = async |from: &str, to: &str| {
                            for t in ["file", "file_slot", "file_no_file"] {
                                let sql = format!("ALTER TABLE {from}{t} RENAME TO {to}{t}");
                                rig.handle().execute_ddl(&sql).await.expect("rename");
                            }
                        };
                        rename("", "x_").await;
                        go.send(()).expect("the load waits");
                        let first = first.await;
                        rename("x_", "").await;
                        let first = first.map_err(|e| TestCaseError::fail(e.to_string()))?;
                        prop_assert_eq!(first.damaged.len(), rows);
                        prop_assert_eq!(first.notes_lost.is_some(), bad_notes);
                    }
                }
                rig.reopen().await;
                // An end without an effect is a whole load.
                let whole = end == End::NoRename && !bad_notes;
                let is_aside = whole || matches!(end, End::Stop(3) | End::NoCommit);
                EARLY[6].fetch_add(u64::from(is_aside && bad_notes), Ordering::Relaxed);
                for load in [2, 3] {
                    let loaded = rig
                        .store()
                        .load()
                        .await
                        .map_err(|e| TestCaseError::fail(format!("load {load}: {e}")))?;
                    let told = if load == 2 && !whole { rows } else { 0 };
                    prop_assert_eq!(loaded.damaged.len(), told, "{:?}", loaded.damaged);
                    let lost_now = load == 2 && bad_notes && !is_aside;
                    prop_assert_eq!(loaded.notes_lost.is_some(), lost_now, "load {}", load);
                    prop_assert_eq!(&Model::of(loaded), &model);
                    let left = texts_on_disk(&rig);
                    prop_assert!(texts.is_subset(&left), "a text went: {left:?}");
                }
                prop_assert!(!of_no_row.exists(), "a text of no row stays");
                let aside = dir.join("undone-deletions.json.damaged.0");
                prop_assert_eq!(aside.is_file(), bad_notes);
                let (_, rows) = everything(&rig).await;
                let files = rows.iter().filter(|r| r.starts_with("file: ")).count();
                prop_assert_eq!(files, KEYS.len(), "`file` rows after the last load");
                Ok(())
            })
        },
    );
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&EARLY_NAMES, &EARLY);
}

// ---- names of slots ----

/// Names that the disk port would take out of the slot folders, or out of the
/// vault.
const BAD_SLOTS: [&str; 10] = [
    "",
    "/etc/x",
    "../x",
    ".holon/slots/../../../x",
    ".holon/slots",
    ".holon/slots/../bases/x",
    ".holon/bases/x",
    "./.holon/slots/x",
    "a.org",
    "d/.b.org.holon-tmp-x-0",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotPlace {
    Row,
    OpenWrite,
    Refusal,
    Wait,
}

const SLOT_PLACES: [SlotPlace; 4] = [
    SlotPlace::Row,
    SlotPlace::OpenWrite,
    SlotPlace::Refusal,
    SlotPlace::Wait,
];
static NAME_ENDS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const NAME_NAMES: [&str; 8] = [
    "bad names in Row",
    "bad names in OpenWrite",
    "bad names in Refusal",
    "bad names in Wait",
    "good names in Row",
    "good names in OpenWrite",
    "good names in Refusal",
    "good names in Wait",
];

fn slot_names(l: &Loaded) -> BTreeSet<&str> {
    let in_files = l.files.iter().flat_map(|f| {
        let write = f.open_write.iter().map(|w| &w.slot);
        let refusal = f.refusal.iter().filter_map(|r| match &r.cause {
            Cause::SecondNameOfSlot { slot } => Some(slot),
            _ => None,
        });
        let waits = f.waits.iter().filter_map(|w| match &w.row {
            Row::Slot(s) => Some(s),
            _ => None,
        });
        write.chain(refusal).chain(waits)
    });
    in_files
        .chain(l.slots.iter().map(|s| &s.name))
        .chain(&l.lost_slots)
        .map(|s| s.0.as_str())
        .collect()
}

/// A load gives a slot name only when it is one of a slot in the vault. A row
/// with another name is damaged; it is told one time.
#[test]
fn a_load_gives_no_slot_name_outside_the_slots() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(384),
        failure_persistence: None,
        ..Config::default()
    });
    let name = prop_oneof![
        3 => (0..BAD_SLOTS.len()).prop_map(|i| (BAD_SLOTS[i], true)),
        2 => (0..SLOTS.len()).prop_map(|i| (SLOTS[i], false)),
    ];
    let draw = (
        name,
        (0..SLOT_PLACES.len()).prop_map(|i| SLOT_PLACES[i]),
        record(0),
        open_write(key(0)),
        slot_row(),
    );
    let result = runner.run(&draw, |((name, bad), at, r, write, slot)| {
        rt.block_on(async {
            const HOLDER: &str = ".holon/slots/the-name";
            let holder = SlotName(HOLDER.to_string());
            let mut rig = Rig::new().await;
            let mut r = FileRecord {
                open_write: None,
                refusal: None,
                waits: Vec::new(),
                ..r
            };
            let mut slot = SlotRow {
                file: key(0),
                ..slot
            };
            match at {
                SlotPlace::Row => slot.name = holder,
                SlotPlace::OpenWrite => {
                    r.open_write = Some(OpenWrite {
                        slot: holder,
                        ..write
                    })
                }
                SlotPlace::Refusal => {
                    r.refusal = Some(Refusal {
                        cause: Cause::SecondNameOfSlot { slot: holder },
                        saw: None,
                        page: None,
                    })
                }
                SlotPlace::Wait => {
                    r.waits = vec![Wait {
                        row: Row::Slot(holder),
                        held: None,
                    }]
                }
            }
            let base = r.base.clone();
            let mut read_only = r.lines.clone();
            read_only.retain(|_, m| *m == LineMark::ReadOnly);
            let mut changes = vec![RecordChange::Record(Arc::new(r))];
            if at == SlotPlace::Row {
                changes.push(RecordChange::Slot(slot));
            }
            ended(rig.store().save(&changes).await)?;
            rig.reopen().await;
            for sql in [
                format!("UPDATE file_sync SET record = replace(record, '{HOLDER}', ?)"),
                format!("UPDATE file_slot SET name = replace(name, '{HOLDER}', ?)"),
            ] {
                rig.handle()
                    .transaction(vec![(sql, vec![turso::Value::Text(name.to_string())])])
                    .await
                    .expect("change the name");
            }
            let place = SLOT_PLACES.iter().position(|p| *p == at).expect("a place");
            NAME_ENDS[place + if bad { 0 } else { 4 }].fetch_add(1, Ordering::Relaxed);
            let loaded = rig
                .store()
                .load()
                .await
                .map_err(|e| TestCaseError::fail(format!("the load stopped: {e}")))?;
            let names = slot_names(&loaded);
            if bad {
                prop_assert!(names.is_empty(), "the load gives {names:?}");
                let file = &loaded.files[0];
                if at == SlotPlace::Row {
                    prop_assert_eq!(&file.base, &base);
                } else {
                    prop_assert!(matches!(file.base, Base::NotKnown(_)), "{:?}", file.base);
                    prop_assert_eq!(&file.lines, &read_only);
                }
                let row = usize::from(at == SlotPlace::Row);
                prop_assert_eq!(loaded.damaged.len(), row, "{:?}", loaded.damaged);
                if at == SlotPlace::Row {
                    let again = load(&rig).await?;
                    prop_assert_eq!(&again.files[&key(0)].base, &base);
                }
            } else {
                prop_assert_eq!(names, BTreeSet::from([name]));
            }
            Ok(())
        })
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&NAME_NAMES, &NAME_ENDS);
}

/// A slot row that was written before the store version or the new ids were in
/// it is whole: the version is not known, no id is new, and nothing is damaged.
#[test]
fn a_slot_row_without_the_later_fields_loads() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(32),
        failure_persistence: None,
        ..Config::default()
    });
    let result = runner.run(
        &(record(0), slot_row(), any::<bool>()),
        |(r, slot, both)| {
            rt.block_on(async {
                let mut rig = Rig::new().await;
                let slot = SlotRow {
                    file: key(0),
                    ..slot
                };
                let changes = [
                    RecordChange::Record(Arc::new(r)),
                    RecordChange::Slot(slot.clone()),
                ];
                ended(rig.store().save(&changes).await)?;
                rig.reopen().await;
                let sql = if both {
                    "UPDATE file_slot SET row = json_remove(row, '$.row.store', '$.row.new_ids')"
                } else {
                    "UPDATE file_slot SET row = json_remove(row, '$.row.new_ids')"
                };
                rig.handle()
                    .transaction(vec![(sql.to_string(), Vec::new())])
                    .await
                    .expect("take the version out");
                let loaded = rig
                    .store()
                    .load()
                    .await
                    .map_err(|e| TestCaseError::fail(format!("the load stopped: {e}")))?;
                prop_assert!(loaded.damaged.is_empty(), "{:?}", loaded.damaged);
                let old = SlotRow {
                    store: if both { None } else { slot.store.clone() },
                    new_ids: Vec::new(),
                    ..slot
                };
                prop_assert_eq!(loaded.slots, vec![old]);
                Ok(())
            })
        },
    );
    if let Err(e) = result {
        panic!("{e}");
    }
}

// ---- the mark of the vault ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Away {
    /// The drive of the vault is not mounted: its folder is empty.
    Drive,
    /// `.holon/` is deleted between two saves.
    StateFolder,
    /// `.holon/` is deleted while a save runs.
    StateFolderInASave,
    /// The vault comes to a device without `.holon/` and without rows.
    NewDevice,
}

const AWAYS: [Away; 4] = [
    Away::Drive,
    Away::StateFolder,
    Away::StateFolderInASave,
    Away::NewDevice,
];
static AWAY_ENDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static IN_SAVE_ENDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const IN_SAVE_NAMES: [&str; 4] = [
    "gone in a save that then fails",
    "gone in a save that then ends well",
    "gone before the first text",
    "no drive after a rebuild of the database",
];

/// A rebuild of the database keeps the record tables and makes `file` anew.
async fn empty_the_file_table(rig: &Rig) {
    rig.handle()
        .transaction(vec![("DELETE FROM file".to_string(), Vec::new())])
        .await
        .expect("empty the file table");
}

fn holon_dir(rig: &Rig) -> std::path::PathBuf {
    rig.vault.path().join(".holon")
}

/// The names in the vault folder that are not the test database.
fn vault_names(rig: &Rig) -> BTreeSet<String> {
    std::fs::read_dir(rig.vault.path())
        .expect("list the vault")
        .map(|e| e.expect("entry").file_name().into_string().expect("a name"))
        .filter(|n| !n.starts_with(".holon-test.db"))
        .collect()
}

fn write_files(rig: &Rig) {
    for k in KEYS {
        let path = rig.vault.path().join(k);
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("make the folder");
        std::fs::write(path, "* a page\n").expect("write the file");
    }
}

/// The records after `.holon/` went: no text of the bases is known, all else
/// is as it was saved.
fn without_texts(m: &Model, found: &Model) -> Model {
    let mut e = m.clone();
    for (k, r) in &mut e.files {
        let f = &found.files[k];
        if r.open_write.is_some() {
            r.open_write = None;
            r.being_taken_in = Some(TakenText::NotKnown);
            r.base = f.base.clone();
        } else if matches!(r.base, Base::Known { .. }) {
            r.base = f.base.clone();
        }
    }
    for (n, s) in &mut e.slots {
        if matches!(s.old, Base::Known { .. }) {
            s.old = found.slots[n].old.clone();
        }
    }
    e
}

/// Only a load makes `.holon/`, and only when a file of the rows is there or
/// no row names a file. A save without it changes nothing.
#[test]
fn only_a_load_makes_the_mark_of_the_vault() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(448),
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (
        prop_oneof![
            1 => (0..AWAYS.len()).prop_map(|i| AWAYS[i]),
            1 => Just(Away::StateFolderInASave),
        ],
        record(0),
        record(1),
        slot_row(),
        prop_oneof![1 => Just(0usize), 3 => 0usize..8],
        any::<bool>(),
    );
    let result = runner.run(&draw, |(away, r0, r1, slot, before, rebuilt)| {
        rt.block_on(async {
            let mut rig = Rig::new().await;
            AWAY_ENDS[AWAYS.iter().position(|a| *a == away).expect("a case")]
                .fetch_add(1, Ordering::Relaxed);
            write_files(&rig);
            if away == Away::NewDevice {
                std::fs::remove_dir_all(holon_dir(&rig)).expect("remove .holon");
                rig.reopen().await;
                prop_assert_eq!(load(&rig).await?, Model::default());
                prop_assert!(holon_dir(&rig).is_dir(), "the load made no .holon/");
                return Ok(());
            }
            let changes = vec![
                RecordChange::Record(Arc::new(r0)),
                RecordChange::Record(Arc::new(r1)),
                RecordChange::Slot(slot),
            ];
            let mut model = Model::default();
            changes.iter().for_each(|c| model.apply(c));
            if away == Away::StateFolderInASave {
                let has_text = model
                    .files
                    .values()
                    .any(|r| r.open_write.is_some() || matches!(r.base, Base::Known { .. }));
                let (reached, at_step) = oneshot::channel();
                let (go, wait) = oneshot::channel();
                rig.store().pause_before_step(Pause {
                    before,
                    reached,
                    go: wait,
                });
                let mut save = rig.store().save(&changes);
                if let Some(r) = until_pause(&mut save, at_step).await {
                    return ended(r);
                }
                std::fs::remove_dir_all(holon_dir(&rig)).expect("remove .holon");
                go.send(()).expect("the save waits");
                let saved = save.await;
                prop_assert!(!holon_dir(&rig).exists(), "the save made .holon/");
                if before == 0 && has_text {
                    IN_SAVE_ENDS[2].fetch_add(1, Ordering::Relaxed);
                    prop_assert!(saved.is_err(), "a text without a folder is saved");
                }
                IN_SAVE_ENDS[usize::from(saved.is_ok())].fetch_add(1, Ordering::Relaxed);
                rig.reopen().await;
                let found = load(&rig).await?;
                let expect = if saved.is_ok() {
                    without_texts(&model, &found)
                } else {
                    Model::default()
                };
                prop_assert_eq!(found, expect);
                return Ok(());
            }
            ended(rig.store().save(&changes).await)?;
            match away {
                Away::Drive => {
                    rig.reopen().await;
                    if rebuilt {
                        empty_the_file_table(&rig).await;
                        IN_SAVE_ENDS[3].fetch_add(1, Ordering::Relaxed);
                    }
                    let aside = tempfile::tempdir().expect("a folder beside");
                    let names = vault_names(&rig);
                    for n in &names {
                        std::fs::rename(rig.vault.path().join(n), aside.path().join(n))
                            .expect("take the drive away");
                    }
                    let gone = rig.store().load().await;
                    prop_assert!(gone.is_err(), "a load without the drive: {gone:?}");
                    prop_assert!(
                        vault_names(&rig).is_empty(),
                        "the load wrote {:?}",
                        vault_names(&rig)
                    );
                    for n in &names {
                        std::fs::rename(aside.path().join(n), rig.vault.path().join(n))
                            .expect("the drive comes back");
                    }
                    prop_assert_eq!(load(&rig).await?, model);
                }
                Away::StateFolder => {
                    std::fs::remove_dir_all(holon_dir(&rig)).expect("remove .holon");
                    let second = rig.store().save(&[RecordChange::End(key(1))]).await;
                    prop_assert!(second.is_err(), "a save without .holon/: {second:?}");
                    prop_assert!(!holon_dir(&rig).exists(), "the save made .holon/");
                    rig.reopen().await;
                    let found = load(&rig).await?;
                    prop_assert!(holon_dir(&rig).is_dir(), "the load made no .holon/");
                    let expect = without_texts(&model, &found);
                    for r in found.files.values() {
                        prop_assert!(
                            !matches!(r.base, Base::Known { .. }),
                            "a base without .holon/: {:?}",
                            r.base
                        );
                    }
                    prop_assert_eq!(found, expect);
                }
                Away::StateFolderInASave | Away::NewDevice => unreachable!("handled above"),
            }
            Ok(())
        })
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    let names: Vec<String> = AWAYS.iter().map(|a| format!("{a:?}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    print_and_check_counts(&names, &AWAY_ENDS);
    print_and_check_counts(&IN_SAVE_NAMES, &IN_SAVE_ENDS);
}

// ---- slots that no row names, and the notes file ----

#[derive(Debug, Clone, Copy)]
enum SlotFolder {
    InState,
    OtherDisk,
    /// The exchange file of the version before, beside its page.
    BesidePage,
    BesidePageInRoot,
}

#[derive(Debug, Clone)]
struct SlotFile {
    folder: SlotFolder,
    n: usize,
    named: bool,
    left: Left,
}

/// The names of a slot at which a removal left a file.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Left {
    First,
    Second,
    Both,
}

fn slot_file() -> impl Strategy<Value = SlotFile> {
    let folder = prop_oneof![
        Just(SlotFolder::InState),
        Just(SlotFolder::OtherDisk),
        Just(SlotFolder::BesidePage),
        Just(SlotFolder::BesidePageInRoot),
    ];
    let left = prop_oneof![Just(Left::First), Just(Left::Second), Just(Left::Both)];
    (folder, 0usize..4, any::<bool>(), left).prop_map(|(folder, n, named, left)| SlotFile {
        folder,
        n,
        named,
        left,
    })
}

impl SlotFile {
    fn name(&self) -> String {
        let n = self.n;
        match self.folder {
            SlotFolder::InState => format!(".holon/slots/k.{n}"),
            SlotFolder::OtherDisk => format!("d/.holon-slots/k.{n}"),
            SlotFolder::BesidePage => format!("d/.b.org.holon-tmp-{n}-{n}"),
            SlotFolder::BesidePageInRoot => format!(".a.org.holon-tmp-0-{n}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotesFile {
    Saved,
    OfTheVersionBefore,
    NoJson,
    NoText,
    /// Another program keeps the file elsewhere; a placeholder stands for it.
    NotHere,
}

const NOTES_FILES: [NotesFile; 5] = [
    NotesFile::Saved,
    NotesFile::OfTheVersionBefore,
    NotesFile::NoJson,
    NotesFile::NoText,
    NotesFile::NotHere,
];
static SIDE_ENDS: [AtomicU64; 17] = [const { AtomicU64::new(0) }; 17];
const SIDE_NAMES: [&str; 17] = [
    "notes saved",
    "notes of the version before",
    "notes not json",
    "notes not text",
    "notes not here",
    "lost slots found",
    "named slots",
    "loads beside a folder that cannot be listed",
    "lost slots found after the folder can be read again",
    "exchange files of the version before found",
    "loads beside a folder that can be listed but not entered",
    "loads beside a folder that goes during the walk",
    "loads that end in an error beside damaged notes",
    "old texts that the disk does not remove",
    "old texts that another program removes",
    "slots at their second name",
    "names that are no text",
];
/// Only Linux can make the last one.
const SIDE_ENDS_HERE: usize = if cfg!(target_os = "linux") { 17 } else { 16 };

/// Takes a permission of a folder away, and gives it back on drop,
/// before the temporary vault is removed.
struct Unreadable(PathBuf);

impl Unreadable {
    fn new(dir: &Path, mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode))
            .expect("take the permission away");
        let inside = std::fs::metadata(dir.join("x")).expect_err("no such file");
        assert!(
            inside.kind() == std::io::ErrorKind::PermissionDenied,
            "{} can still be entered without permission: the test runs as root \
             and checks nothing",
            dir.display()
        );
        Self(dir.to_path_buf())
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755))
            .expect("give the permission back");
    }
}

/// A folder with slots below it, or its folder of slots.
fn folder(name: &str, inner: bool) -> String {
    if inner {
        format!("{name}/.holon-slots")
    } else {
        name.to_string()
    }
}

fn link(target: &Path, at: &Path) {
    std::os::unix::fs::symlink(target, at).expect("make a link");
}

/// `lost_slots` holds each file in a slot folder that no row names, and no
/// other file; one at the second name of a slot counts as that slot. The notes
/// come back as saved; old entries load as put back; a damaged notes file is
/// moved aside and said. A folder that cannot be listed or entered stops only
/// itself: its slots come at the first load after it can be read again. A
/// folder that goes during the walk has no slots. A text of no row that cannot
/// be removed stops nothing, and goes at a later load. A load that ends in an
/// error leaves the damaged notes for the next one.
#[test]
fn lost_slots_and_notes_come_back_as_they_are() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(256),
        failure_persistence: None,
        ..Config::default()
    });
    let draw = (
        prop::collection::vec(slot_file(), 0..6),
        slot_row(),
        prop::collection::vec(note(), 0..3),
        (0..NOTES_FILES.len()).prop_map(|i| NOTES_FILES[i]),
        prop::option::of((prop_oneof![Just(0o000), Just(0o444)], any::<bool>())),
        prop::option::of((any::<bool>(), any::<bool>())),
        (
            any::<bool>(),
            prop::option::of((
                prop_oneof![
                    Just(std::io::ErrorKind::PermissionDenied),
                    Just(std::io::ErrorKind::NotFound)
                ],
                any::<bool>(),
            )),
            any::<bool>(),
        ),
    );
    let result = runner.run(
        &draw,
        |(files, slot, notes, notes_file, unreadable, goes, (late_error, old_text, no_text))| {
            let unreadable = unreadable.map(|(mode, inner)| (mode, folder("u", inner)));
            rt.block_on(async {
                let mut rig = Rig::new().await;
                let root = rig.vault.path().to_path_buf();
                let mut changes = Vec::new();
                let mut lost = BTreeSet::new();
                let files: BTreeMap<String, (bool, Left)> = files
                    .iter()
                    .map(|f| (f.name(), (f.named, f.left)))
                    .collect();
                for (name, (named, left)) in &files {
                    let path = root.join(name);
                    std::fs::create_dir_all(path.parent().expect("a folder")).expect("slot folder");
                    if *left != Left::Second {
                        std::fs::write(&path, "* came off\n").expect("a slot file");
                    }
                    if *left != Left::First {
                        std::fs::write(root.join(format!("{name}.going")), "* came off\n")
                            .expect("a file at the second name");
                        SIDE_ENDS[15].fetch_add(1, Ordering::Relaxed);
                    }
                    if *named {
                        changes.push(RecordChange::Slot(SlotRow {
                            name: SlotName(name.clone()),
                            ..slot.clone()
                        }));
                    } else {
                        lost.insert(name.clone());
                    }
                }
                // A probe of the disk port, slots in a dot folder and behind a
                // link, and names beside the form of an exchange file: none of
                // them is a lost slot.
                for dir in [
                    ".holon/slots",
                    "e/.holon-slots",
                    ".git/.holon-slots",
                    "f/.holon-slots",
                    "e/.x.org.holon-tmp-1-1",
                ] {
                    std::fs::create_dir_all(root.join(dir)).expect("a folder");
                }
                std::fs::write(root.join(".holon/slots/try.1-2.a"), "").expect("a probe");
                std::fs::write(root.join(".git/.holon-slots/k.9"), "x").expect("in a dot folder");
                std::fs::write(root.join("f/.holon-slots/k.9"), "x").expect("behind a link");
                std::fs::write(root.join(".git/.a.org.holon-tmp-0-0"), "x")
                    .expect("in a dot folder");
                std::fs::write(root.join("e/.a.org.holon-tmp-a-0"), "x").expect("another name");
                std::fs::write(root.join("e/a.org.holon-tmp-0-0"), "x").expect("another name");
                link(&root.join("f"), &root.join("g"));
                link(
                    &root.join("f/.holon-slots/k.9"),
                    &root.join("e/.holon-slots/k.8"),
                );
                // `f/` itself is a real folder: its slot is lost too.
                lost.insert("f/.holon-slots/k.9".to_string());
                let hidden = "u/.holon-slots/k.7";
                if unreadable.is_some() {
                    std::fs::create_dir_all(root.join("u/.holon-slots")).expect("a folder");
                    std::fs::write(root.join(hidden), "x").expect("a slot in it");
                }
                if let Some((inner, file_comes)) = goes {
                    std::fs::create_dir_all(root.join("w/.holon-slots")).expect("a folder");
                    std::fs::write(root.join("w/.holon-slots/k.6"), "x").expect("a slot in it");
                    *rig.fs.goes.lock().expect("goes") =
                        Some((root.join(folder("w", inner)), file_comes));
                    SIDE_ENDS[11].fetch_add(1, Ordering::Relaxed);
                }

                let dir = holon_filesystem::undone_deletions_file::in_org_folder(&root);
                let path = holon_filesystem::undone_deletions_file::path(&dir);
                let mut expect_notes = Vec::new();
                match notes_file {
                    NotesFile::Saved | NotesFile::NotHere => {
                        changes.push(RecordChange::Notes(notes.clone()));
                        expect_notes = notes;
                    }
                    NotesFile::OfTheVersionBefore => {
                        let put_back = BaseSidecars::hash("p\n* line\n");
                        let old = vec![
                            holon_filesystem::undone_deletions_file::UndoneDeletionRecord {
                                block: line(1).to_string(),
                                root: line(0).to_string(),
                                file: "a.org".into(),
                                copy_files: vec!["d/b.org".into()],
                                put_back: put_back.clone(),
                            },
                        ];
                        holon_filesystem::undone_deletions_file::save(&RealFileSystem, &dir, &old)
                            .await
                            .expect("the notes of today");
                        let bytes: [u8; 32] = hex::decode(&put_back)
                            .expect("hex")
                            .try_into()
                            .expect("32 bytes");
                        expect_notes = vec![LineNote::PutBack {
                            line: line(1),
                            seen: TextHash(bytes),
                        }];
                    }
                    NotesFile::NoJson | NotesFile::NoText => {
                        std::fs::create_dir_all(&dir).expect("the notes folder");
                        let bytes: &[u8] = if notes_file == NotesFile::NoJson {
                            b"[{\"block\": 1"
                        } else {
                            b"\xff\xfe"
                        };
                        std::fs::write(&path, bytes).expect("damaged notes");
                    }
                }
                rig.store()
                    .save(&changes)
                    .await
                    .map_err(|e| TestCaseError::fail(e.to_string()))?;
                let old_text = old_text.map(|(kind, copy)| {
                    let name = if copy {
                        format!("{0}-{0}.text", "0".repeat(64))
                    } else {
                        "0".repeat(64)
                    };
                    let path = bases_dir(&rig).join(name);
                    std::fs::create_dir_all(bases_dir(&rig)).expect("the bases");
                    std::fs::write(&path, "* old\n").expect("a text of no row");
                    *rig.fs.no_remove.lock().expect("no_remove") = Some((path.clone(), kind));
                    let i = if kind == std::io::ErrorKind::NotFound {
                        14
                    } else {
                        13
                    };
                    SIDE_ENDS[i].fetch_add(1, Ordering::Relaxed);
                    path
                });
                let no_text = usize::from(no_text && cfg!(target_os = "linux"));
                if no_text == 1 {
                    use std::os::unix::ffi::OsStrExt;
                    let name = std::ffi::OsStr::from_bytes(b"k.\xff");
                    std::fs::write(root.join(".holon/slots").join(name), "x").expect("a slot");
                    SIDE_ENDS[16].fetch_add(1, Ordering::Relaxed);
                }
                rig.reopen().await;
                let damaged = matches!(notes_file, NotesFile::NoJson | NotesFile::NoText);
                if notes_file == NotesFile::NotHere {
                    let placeholder = dir.join(".undone-deletions.json.icloud");
                    std::fs::rename(&path, &placeholder).expect("take the notes away");
                    let stopped = rig.store().load().await;
                    prop_assert!(stopped.is_err(), "a load without the notes: {stopped:?}");
                    let stopped = rig.store().save(&[RecordChange::Notes(Vec::new())]).await;
                    prop_assert!(stopped.is_err(), "a save over the notes");
                    prop_assert!(!path.exists(), "new notes beside the placeholder");
                    std::fs::rename(&placeholder, &path).expect("the notes come back");
                }
                if late_error {
                    *rig.fs.no_list.lock().expect("no_list") = Some(root.clone());
                    let stopped = rig.store().load().await;
                    prop_assert!(stopped.is_err(), "a vault that cannot be listed");
                    *rig.fs.no_list.lock().expect("no_list") = None;
                    SIDE_ENDS[12].fetch_add(u64::from(damaged), Ordering::Relaxed);
                }
                let locked = unreadable
                    .as_ref()
                    .map(|(mode, dir)| Unreadable::new(&root.join(dir), *mode));
                let loaded = rig
                    .store()
                    .load()
                    .await
                    .map_err(|e| TestCaseError::fail(format!("load: {e}")))?;
                prop_assert_eq!(loaded.damaged.len(), no_text, "{:?}", loaded.damaged);
                let found: BTreeSet<String> =
                    loaded.lost_slots.iter().map(|s| s.0.clone()).collect();
                prop_assert_eq!(found, lost.clone());
                SIDE_ENDS[9].fetch_add(
                    lost.iter().filter(|n| n.contains(".holon-tmp-")).count() as u64,
                    Ordering::Relaxed,
                );
                if let Some(locked) = locked {
                    let can_be_listed = unreadable.is_some_and(|(mode, _)| mode != 0);
                    SIDE_ENDS[if can_be_listed { 10 } else { 7 }].fetch_add(1, Ordering::Relaxed);
                    drop(locked);
                    let again = rig.store().load().await.map_err(|e| {
                        TestCaseError::fail(format!("load after the permission: {e}"))
                    })?;
                    let found: BTreeSet<String> =
                        again.lost_slots.iter().map(|s| s.0.clone()).collect();
                    let mut all = lost.clone();
                    all.insert(hidden.to_string());
                    prop_assert_eq!(found, all);
                    SIDE_ENDS[8].fetch_add(1, Ordering::Relaxed);
                }
                prop_assert_eq!(&loaded.notes, &expect_notes);
                prop_assert_eq!(
                    loaded.notes_lost.is_some(),
                    damaged,
                    "{:?}",
                    loaded.notes_lost
                );
                if damaged {
                    prop_assert!(!path.exists(), "the damaged notes stay");
                    prop_assert!(
                        dir.join("undone-deletions.json.damaged.0").is_file(),
                        "the damaged notes are not moved aside"
                    );
                }
                if let Some(old_text) = old_text {
                    *rig.fs.no_remove.lock().expect("no_remove") = None;
                    rig.store()
                        .load()
                        .await
                        .map_err(|e| TestCaseError::fail(format!("the next load: {e}")))?;
                    prop_assert!(!old_text.exists(), "a text of no row stays");
                }
                SIDE_ENDS[NOTES_FILES
                    .iter()
                    .position(|n| *n == notes_file)
                    .expect("a case")]
                .fetch_add(1, Ordering::Relaxed);
                SIDE_ENDS[5].fetch_add(lost.len() as u64, Ordering::Relaxed);
                SIDE_ENDS[6].fetch_add(
                    files.values().filter(|(named, _)| *named).count() as u64,
                    Ordering::Relaxed,
                );
                Ok(())
            })
        },
    );
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&SIDE_NAMES[..SIDE_ENDS_HERE], &SIDE_ENDS[..SIDE_ENDS_HERE]);
}
