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
use holon_api::BlockWriteField;
use holon_api::ContentType;
use holon_api::DrawerFault;
use holon_api::EntityUri;
use holon_api::FieldFormat;
use holon_api::LossKind;
use holon_api::QuantityCell;
use holon_api::RemovedTag;
use holon_api::RenderLoss;
use holon_api::Value;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::Scope;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::WhyKept;
use holon_file_sync::format::Format;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::record::*;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::UnreadPlace;
use holon_file_sync::types::WallTime;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_file_sync_ports::disk::DiskFiles;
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
use proptest::test_runner::TestCaseResult;
use proptest::test_runner::TestRunner;
use tokio::sync::broadcast;
use tokio::sync::oneshot;

use crate::setup::run_side_by_side;

const FILE_TABLE: &str = include_str!("../../holon-turso/sql/schema/files.sql");
const BLOCK_TABLE: &str = include_str!("../../holon-turso/sql/schema/blocks.sql");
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
        let sql: String = [FILE_TABLE, BLOCK_TABLE, HISTORY_TABLE]
            .iter()
            .flat_map(|t| t.lines())
            .map(|l| l.split_once("--").map_or(l, |(code, _)| code))
            .collect::<Vec<_>>()
            .join("\n");
        for ddl in sql.split(';').filter(|s| !s.trim().is_empty()) {
            db.handle
                .execute_ddl(ddl)
                .await
                .expect("the file, block and history tables of today");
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
                Arc::new(DiskFiles::open(
                    &self.vault.path().canonicalize().expect("the vault"),
                    ["org"],
                )),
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
    hidden: BTreeMap<LineId, Hidden>,
    kept: BTreeMap<FileKey, KeptRow>,
    gone_together: GoneTogether,
    joined: bool,
    notes: Vec<LineNote>,
    /// The pages with a create event in the history table.
    history: BTreeSet<PageId>,
}

impl Model {
    /// No record of a file or of a page says anything about the joined store.
    fn joined(self) -> Self {
        Self {
            files: BTreeMap::new(),
            no_file: BTreeMap::new(),
            gone_together: GoneTogether::default(),
            joined: true,
            ..self
        }
    }

    fn of(loaded: Loaded) -> Self {
        let mut m = Self {
            notes: loaded.notes,
            gone_together: loaded.gone_together,
            joined: loaded.joined,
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
        for h in loaded.hidden {
            assert!(
                m.hidden.insert(h.line.clone(), h).is_none(),
                "two rows of one deleted line"
            );
        }
        for k in loaded.kept {
            assert!(
                m.kept.insert(k.at.clone(), k).is_none(),
                "two rows of one copy"
            );
        }
        m
    }

    fn apply(&mut self, change: &RecordChange) {
        match change {
            // A file without a record loads without one, marked or not.
            RecordChange::Mark {
                file,
                text,
                old_title,
            } => {
                if let Some(f) = self.files.get_mut(file) {
                    f.being_taken_in = Some(*text);
                    f.old_title = old_title.clone().or(f.old_title.take());
                }
            }
            RecordChange::OtherMarks(other) => {
                if let Some(f) = self.files.get_mut(&other.file) {
                    f.learn(other)
                }
            }
            RecordChange::Record(r) => {
                self.files.insert(r.file.clone(), (**r).clone());
            }
            RecordChange::End { file, page } => {
                if self.files.get(file).is_some_and(|f| f.page == *page) {
                    self.files.remove(file);
                }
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
            RecordChange::Hidden(h) => {
                if self.hidden.get(&h.line).is_none_or(|old| h.replaces(old)) {
                    self.hidden.insert(h.line.clone(), h.clone());
                }
            }
            RecordChange::EndHidden { line, at } => {
                if self.hidden.get(line).is_some_and(|h| h.at == *at) {
                    self.hidden.remove(line);
                }
            }
            RecordChange::Kept(k) => {
                let row = k.clone().over(self.kept.get(&k.at));
                self.kept.insert(k.at.clone(), row);
            }
            RecordChange::EndKept { copy, saved } => {
                if self.kept.get(copy).is_some_and(|k| k.saved == *saved) {
                    self.kept.remove(copy);
                }
            }
            RecordChange::JoinRead => self.joined = false,
            RecordChange::GoneTogether(gone) => self.gone_together = gone.clone(),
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
    // A row does not say how young its text was, so it loads as young.
    (text(), stamp()).prop_map(|(text, stamp)| Shown {
        text,
        stamp,
        young: true,
    })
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

/// Never a move: the core saves no open write for it.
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
        Just(LineMark::CutCopy),
        Just(LineMark::ReadOnly),
        Just(LineMark::NotOut),
        (
            prop::option::of(stored_block().prop_map(Box::new)),
            prop::option::of((0u64..40_000).prop_map(Duration::from_millis)),
            any::<bool>(),
            prop::option::of(stored_block().prop_map(Box::new)),
        )
            .prop_map(|(was, left, with_file, original)| LineMark::Waits {
                was,
                left,
                with_file,
                original,
            }),
    ]
}

fn cause() -> impl Strategy<Value = Cause> {
    prop_oneof![
        (0usize..3).prop_map(|i| Cause::SecondFile { home: key(i) }),
        Just(Cause::Emptied),
        reason().prop_map(Cause::NoPage),
        Just(Cause::CutInLetter),
        reason().prop_map(Cause::CannotWrite),
        Just(Cause::ShareNotHere),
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
        (0usize..3).prop_map(|i| Row::FreePath(key(i))),
        (0usize..3).prop_map(|i| Row::NoFile(page(i))),
    ];
    let held = prop_oneof![
        2 => hash().prop_map(Held::Text),
        1 => Just(Held::Unreadable),
        1 => Just(Held::Silent),
        1 => Just(Held::Nothing),
    ];
    (row, held).prop_map(|(row, held)| Wait { row, held })
}

/// What a file that the version before saved owes: work that needs the text of
/// the last sync, so nothing without that text.
fn owed_from(base: &Base) -> BTreeSet<Owed> {
    match base {
        Base::Known { .. } => BTreeSet::from([Owed::Rows, Owed::Images]),
        Base::None | Base::NotKnown(_) => BTreeSet::new(),
    }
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

fn lines() -> impl Strategy<Value = BTreeSet<LineId>> {
    prop::collection::btree_set((0usize..4).prop_map(line), 0..3)
}

fn refusal() -> impl Strategy<Value = Refusal> {
    (
        cause(),
        prop::option::of(hash()),
        lines(),
        prop::option::of(hash()),
    )
        .prop_map(|(cause, saw, names, page)| Refusal {
            cause,
            saw,
            names,
            page,
        })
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
            prop::option::of(refusal()),
            prop::collection::vec(wait(), 0..2),
            prop::collection::btree_set(owed(), 0..3),
        ),
        (
            prop::option::of(hash()),
            any::<bool>(),
            prop::option::of(stamp()),
            prop::collection::btree_map(
                (0usize..4).prop_map(line),
                prop_oneof![Just(i128::MIN), -2i128..3, Just(i128::MAX)],
                0..3,
            ),
        ),
        (
            any::<bool>(),
            other_file(),
            old_title(),
            any::<bool>(),
            synced_folder(),
        ),
    )
        .prop_map(
            move |(
                (p, base, store, format, being_taken_in, open_write),
                (lines, new_ids, refusal, waits, owes),
                (stored, paired, saved, over),
                (base_young, base_file, old_title, home_unread, folder),
            )| FileRecord {
                file: k.clone(),
                page: page(p),
                base,
                store: store.map(|s| StoreVersion(s.to_string())),
                stored,
                paired,
                format: format.map(|f| FormatVersion(f.to_string())),
                saved,
                over,
                being_taken_in,
                open_write,
                lines,
                new_ids,
                refusal,
                waits,
                owes,
                base_young,
                base_file,
                old_title,
                folder,
                home_unread,
            },
        )
}

fn other_file() -> impl Strategy<Value = Option<FileKey>> {
    prop::option::of((0usize..3).prop_map(key))
}

/// The empty one is the folder of the vault, not an unknown one.
fn synced_folder() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![Just(""), Just("A folder/b")].prop_map(String::from))
}

fn old_title() -> impl Strategy<Value = Option<String>> {
    prop::option::of(prop_oneof![Just(""), Just("An old \"title\"")].prop_map(String::from))
}

fn other_marks() -> impl Strategy<Value = OtherMarks> {
    let marks = prop::collection::btree_map((0usize..4).prop_map(line), mark(), 0..3);
    // The page as in `End`.
    (0usize..3, any::<bool>(), marks, prop::option::of(text())).prop_map(
        |(i, other, marks, first_at)| OtherMarks {
            file: key(i),
            page: page(if other { i + KEYS.len() } else { i }),
            marks,
            first_at,
        },
    )
}

fn holds() -> impl Strategy<Value = Holds> {
    prop_oneof![
        Just(Holds::Own),
        (0usize..3).prop_map(|p| Holds::Other(page(p))),
        Just(Holds::NotKnown),
    ]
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

fn store() -> impl Strategy<Value = Option<StoreVersion>> {
    let version = prop_oneof![Just("v1"), Just("v2"), Just("")];
    prop::option::of(version.prop_map(|v| StoreVersion(v.to_string())))
}

fn slot_row() -> impl Strategy<Value = SlotRow> {
    (
        slot_name(),
        0usize..3,
        0usize..3,
        base(),
        (
            (stamp(), hash()),
            (lines(), lines()),
            holds(),
            prop::option::of((stamp(), hash())),
        ),
        -3i64..3,
        prop::option::of(-3i64..3),
        (lines(), store()),
        new_ids(),
        (0u64..10_000).prop_map(Duration::from_millis),
    )
        .prop_map(
            |(
                name,
                p,
                k,
                old,
                (decided, (pasted, copies), holds, read),
                came_off,
                changed,
                (back, store),
                new_ids,
                was_page_for,
            )| SlotRow {
                name,
                page: page(p),
                file: key(k),
                old,
                decided,
                came_off: WallTime(came_off),
                changed: changed.map(WallTime),
                back,
                pasted,
                copies,
                store,
                new_ids,
                was_page_for,
                holds,
                read,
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
            (0usize..3).prop_map(|k| WhyNoFile::Going { at: key(k) }),
        ],
        base(),
        store(),
        prop::option::of(hash()),
        0usize..3,
        prop::collection::btree_map((0usize..4).prop_map(line), mark(), 0..3),
    )
        .prop_map(|(p, why, base, store, state, k, lines)| NoFile {
            page: page(p),
            why,
            base,
            base_file: key(k),
            lines,
            store,
            state,
        })
}

const FIELDS: [&str; 11] = [
    "content",
    "content_type",
    "source_language",
    "source_name",
    "marks",
    "collapsed",
    "widget_only",
    "block_type",
    "tags",
    "task_state",
    "DEADLINE",
];

fn field(i: usize) -> BlockWriteField {
    BlockWriteField::parse(FIELDS[i]).expect("a field that can be written")
}

fn hidden() -> impl Strategy<Value = Hidden> {
    (
        0usize..2,
        prop::collection::vec(((0..FIELDS.len()).prop_map(field), value()), 0..3),
        -2i64..3,
        prop::collection::vec(stored_block(), 0..3),
        any::<bool>(),
    )
        .prop_map(|(l, fields, at, moved_off, back)| Hidden {
            line: line(l),
            fields,
            moved_off,
            back,
            at: WallTime(at),
        })
}

/// One of each kind.
fn loss_kinds() -> Vec<LossKind> {
    let word = || "a \"word\"\n".to_string();
    vec![
        LossKind::NoHeadlineDrawerKey,
        LossKind::NoFileDrawerKey,
        LossKind::NoHeaderArgKey,
        LossKind::Unreadable,
        LossKind::NoReading,
        LossKind::NotText,
        LossKind::NoPlace,
        LossKind::OtherValueInFile(word()),
        LossKind::IdInUnreadDrawer(DrawerFault::BlankLineBefore),
        LossKind::IdInUnreadDrawer(DrawerFault::BlankLineInside),
        LossKind::DrawerStaysAsText(DrawerFault::NoPropertyLine(word())),
        LossKind::IdInBody,
        LossKind::IdMovedFromBody,
        LossKind::SeveralIdLines(vec![word(), String::new()]),
        LossKind::IdLineRemoved,
        LossKind::NoKeywordLine,
        LossKind::WrittenBeforeSource,
        LossKind::WrittenAfterSource,
        LossKind::UndeclaredTaskState(vec![word()]),
        LossKind::MixedLineBreaks,
        LossKind::ReadsBackAs(word()),
        LossKind::IdAdded,
        LossKind::OldTitleLineRemoved(word()),
        LossKind::TitleLineRemoved,
        LossKind::TaskKeywordLineRemoved,
        LossKind::Refused(word()),
    ]
}

fn a_loss(value: &str, kind: LossKind) -> RenderLoss {
    RenderLoss {
        block: line(0),
        field: "field".to_string(),
        value: value.to_string(),
        kind,
    }
}

fn kept() -> impl Strategy<Value = KeptRow> {
    let kinds = loss_kinds();
    let word = || prop_oneof![Just(""), Just("a \"value\"\n")].prop_map(String::from);
    let loss = (0usize..4, word(), word(), 0..kinds.len()).prop_map(move |(l, field, value, k)| {
        RenderLoss {
            block: line(l),
            field,
            value,
            kind: kinds[k].clone(),
        }
    });
    let place = prop_oneof![
        (0usize..3).prop_map(|i| UnreadPlace::File(key(i))),
        prop_oneof![Just(""), Just("d/e")].prop_map(|f| UnreadPlace::Folder(f.to_string())),
        Just(UnreadPlace::LockFile("/v/.git/index.lock".to_string())),
    ];
    (
        0usize..3,
        prop::collection::vec(loss, 0..3),
        prop::option::of(((0usize..3).prop_map(page), place)),
        -2i64..3,
        any::<bool>(),
        prop::option::of((
            (0usize..3).prop_map(page),
            prop_oneof![
                prop::option::of((0usize..3).prop_map(line)).prop_map(WhyKept::SameWord),
                Just(WhyKept::BothStand)
            ],
        )),
    )
        .prop_map(|(i, lost, may_be_in, saved, dismissed, why)| KeptRow {
            why,
            at: key(i),
            lost,
            may_be_in,
            saved: WallTime(saved),
            dismissed,
        })
}

proptest! {
    /// The model of the records takes its rows from `KeptRow::over` too, so only
    /// this test sees a close that also closes the notice of a later copy.
    #[test]
    fn a_close_ends_only_the_notice_that_the_user_saw(new in kept(), old in kept()) {
        let row = new.clone().over(Some(&old));
        if new.dismissed && new.saved != old.saved {
            prop_assert_eq!(row, old);
        } else {
            prop_assert_eq!((row.dismissed, row.saved), (new.dismissed, new.saved));
            let went = |row: &KeptRow| matches!(row.why, Some((_, WhyKept::SameWord(_))));
            let stands = matches!(row.why, Some((_, WhyKept::BothStand)));
            prop_assert_eq!(went(&row), went(&new) || went(&old));
            prop_assert!(row.why.is_none() || row.why == new.why || row.why == old.why);
            prop_assert!(!stands || new.why == old.why);
        }
    }
}

fn gone_together() -> impl Strategy<Value = GoneTogether> {
    let pages =
        prop::collection::btree_map((0usize..3).prop_map(page), (0usize..3).prop_map(key), 0..3);
    (pages, any::<bool>()).prop_map(|(pages, none_left)| GoneTogether { pages, none_left })
}

fn note() -> impl Strategy<Value = LineNote> {
    prop_oneof![
        (0usize..4, hash()).prop_map(|(l, seen)| LineNote::PutBack {
            line: line(l),
            seen
        }),
        (
            0usize..4,
            prop_oneof![
                Just(Overruled::Place),
                Just(Overruled::Life),
                Just(Overruled::OldText)
            ]
        )
            .prop_map(|(l, what)| LineNote::Overruled {
                line: line(l),
                what
            }),
        (0usize..3, "[a ]{0,3}").prop_map(|(p, title)| LineNote::OldTitle {
            page: page(p),
            title
        }),
        (0usize..3, prop::option::of(slot_name()), lines()).prop_map(|(p, by, lines)| {
            LineNote::Lacking {
                page: page(p),
                by,
                lines,
            }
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
        // A file has the page with its number or the one after the files.
        1 => (0usize..3, any::<bool>()).prop_map(|(i, other)| RecordChange::End {
            file: key(i),
            page: page(if other { i + KEYS.len() } else { i }),
        }),
        2 => (0usize..3, taken(), old_title()).prop_map(|(i, text, old_title)| RecordChange::Mark {
            file: key(i),
            text,
            old_title,
        }),
        2 => other_marks().prop_map(RecordChange::OtherMarks),
        1 => gone_together().prop_map(RecordChange::GoneTogether),
        2 => slot_row().prop_map(RecordChange::Slot),
        1 => slot_name().prop_map(RecordChange::EndSlot),
        1 => no_file().prop_map(RecordChange::NoFile),
        1 => (0usize..3).prop_map(|p| RecordChange::EndNoFile(page(p))),
        3 => hidden().prop_map(RecordChange::Hidden),
        2 => (0usize..2, -2i64..3).prop_map(|(l, at)| RecordChange::EndHidden {
            line: line(l),
            at: WallTime(at),
        }),
        1 => kept().prop_map(RecordChange::Kept),
        1 => (0usize..3, -2i64..3).prop_map(|(i, at)| RecordChange::EndKept {
            copy: key(i),
            saved: WallTime(at),
        }),
        2 => prop::collection::vec(note(), 0..3).prop_map(RecordChange::Notes),
        1 => (0usize..3, 0u64..3).prop_map(|(p, no)| RecordChange::History { page: page(p), no: ChangeNo(no) }),
        1 => Just(RecordChange::JoinRead),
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
    /// The store of another device takes the place of this one.
    Joined,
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
        1 => Just(Act::Joined),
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

const END_NAMES: [&str; 25] = [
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
    "joins",
    "writes that failed before the commit, read back as before",
    "writes that failed after the commit, read back as after",
    "saves that hung, with a load and a save that gave up",
    "saves that ended before the step of their hang",
];
/// The ends from this one on need an [`Act::Hangs`].
const HANG_ENDS: usize = 23;
static ENDS: [AtomicU64; 25] = [const { AtomicU64::new(0) }; 25];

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
    if loaded.joined {
        let versions = rig.store().store_versions().await;
        let versions = versions.map_err(|e| TestCaseError::fail(format!("versions: {e}")))?;
        prop_assert!(
            versions.is_empty(),
            "a file is not read since the join: {versions:?}"
        );
    }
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
        RecordChange::Mark { file, text, .. } => before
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
            RecordChange::Mark { file: k, .. } | RecordChange::End { file: k, .. } => {
                Some(k.clone())
            }
            RecordChange::Record(r) => Some(r.file.clone()),
            RecordChange::OtherMarks(other) => Some(other.file.clone()),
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
        Act::Joined => {
            ended(rig.store().joined().await)?;
            let mut next = all("joins", &[]);
            for m in &mut next {
                m.model = std::mem::take(&mut m.model).joined();
            }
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

/// One case for each kind of each closed enum and each condition of a change;
/// the drawn cases alone can miss one.
fn one_case_for_each_kind() -> Vec<Vec<Act>> {
    let plain = |file: usize| FileRecord {
        file: key(file),
        page: page(file),
        base: Base::None,
        base_young: true,
        base_file: Some(key(2)),
        old_title: Some("old".to_string()),
        folder: Some(String::new()),
        home_unread: true,
        store: None,
        stored: Some(TextHash::of("stored")),
        paired: true,
        format: None,
        saved: Some(Stamp {
            modified_ns: 3,
            size: 2,
            inode: 1,
        }),
        over: BTreeMap::from([(line(0), i128::MIN), (line(1), i128::MAX)]),
        being_taken_in: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        waits: Vec::new(),
        owes: BTreeSet::new(),
    };
    let record = |r: FileRecord| RecordChange::Record(Arc::new(r));
    let reason = || Reason("why".to_string());
    let slot = || SlotName(SLOTS[0].to_string());
    let lines = || BTreeSet::from([line(0), line(1)]);
    let shown = || Shown {
        text: Arc::from(TEXTS[1]),
        stamp: Stamp {
            modified_ns: 1,
            size: 1,
            inode: 1,
        },
        young: true,
    };
    let mut changes = Vec::new();
    for base in [
        Base::None,
        Base::NotKnown(reason()),
        Base::Known {
            text: Arc::from(TEXTS[1]),
            stamp: None,
        },
    ] {
        changes.push(record(FileRecord { base, ..plain(0) }));
    }
    for taken in [TakenText::NotKnown, TakenText::Known(TextHash::of("t"))] {
        let being_taken_in = Some(taken);
        changes.push(record(FileRecord {
            being_taken_in,
            ..plain(0)
        }));
    }
    let was = StoredBlock {
        block: Block::new_text(line(3), page(0), "was"),
        place: Place {
            parent: page(0),
            after: None,
        },
    };
    changes.push(record(FileRecord {
        lines: BTreeMap::from([
            (line(0), LineMark::Copy),
            (line(1), LineMark::ReadOnly),
            (line(2), LineMark::NotOut),
            (
                line(3),
                LineMark::Waits {
                    was: Some(Box::new(was.clone())),
                    left: Some(Duration::from_nanos(1)),
                    with_file: true,
                    original: Some(Box::new(was.clone())),
                },
            ),
            (line(4), LineMark::CutCopy),
        ]),
        waits: [
            Row::Record(key(1)),
            Row::OnDisk(key(1)),
            Row::Page(page(1)),
            Row::Slot(slot()),
            Row::FreePath(key(1)),
            Row::NoFile(page(1)),
        ]
        .into_iter()
        .zip([
            Held::Nothing,
            Held::Unreadable,
            Held::Silent,
            Held::Text(TextHash::of("held")),
            Held::Nothing,
            Held::Nothing,
        ])
        .map(|(row, held)| Wait { row, held })
        .collect(),
        owes: BTreeSet::from([
            Owed::Rows,
            Owed::Images,
            Owed::HistoryEntry(ChangeNo(1)),
            Owed::Command(Wrote::File),
            Owed::Command(Wrote::Removal),
        ]),
        ..plain(0)
    }));
    for change in [
        FileChange::New {
            path: key(0),
            text: Arc::from(TEXTS[2]),
        },
        FileChange::Exchange {
            path: key(0),
            expect: shown(),
            text: Arc::from(TEXTS[2]),
        },
        FileChange::Remove {
            path: key(0),
            expect: shown(),
        },
    ] {
        changes.push(record(FileRecord {
            open_write: Some(OpenWrite {
                change,
                lines: lines(),
                slot: slot(),
            }),
            ..plain(0)
        }));
    }
    for cause in [
        Cause::SecondFile { home: key(1) },
        Cause::Emptied,
        Cause::NoPage(reason()),
        Cause::CutInLetter,
        Cause::CannotWrite(reason()),
        Cause::ShareNotHere,
        Cause::NoPath(reason()),
        Cause::PathTaken { by: page(1) },
        Cause::DiskRefuses(reason()),
        Cause::WouldLose { line: line(0) },
        Cause::SecondNameOfSlot { slot: slot() },
    ] {
        changes.push(record(FileRecord {
            refusal: Some(Refusal {
                cause,
                saw: None,
                names: lines(),
                page: None,
            }),
            ..plain(0)
        }));
    }
    changes.push(RecordChange::Slot(SlotRow {
        name: slot(),
        page: page(0),
        file: key(0),
        old: Base::None,
        new_ids: Vec::new(),
        decided: (shown().stamp, TextHash::of("d")),
        came_off: WallTime(1),
        changed: None,
        back: lines(),
        pasted: BTreeSet::from([line(2)]),
        copies: BTreeSet::from([line(3)]),
        store: None,
        was_page_for: Duration::ZERO,
        holds: Holds::Other(page(1)),
        read: Some((shown().stamp, TextHash::of("read"))),
    }));
    for why in [
        WhyNoFile::GoneWithNews,
        WhyNoFile::Replaced {
            by: page(1),
            at: key(1),
        },
        WhyNoFile::Going { at: key(1) },
    ] {
        changes.push(RecordChange::NoFile(NoFile {
            page: page(0),
            why,
            base: Base::None,
            base_file: key(1),
            lines: BTreeMap::from([(line(0), LineMark::Copy)]),
            store: Some(StoreVersion("v".to_string())),
            state: Some(TextHash::of("state")),
        }));
    }
    changes.push(RecordChange::Kept(KeptRow {
        why: None,
        at: key(0),
        lost: (loss_kinds().into_iter())
            .map(|kind| a_loss("lost", kind))
            .collect(),
        may_be_in: Some((page(1), UnreadPlace::Folder("d".to_string()))),
        saved: WallTime(1),
        dismissed: true,
    }));
    changes.push(RecordChange::GoneTogether(GoneTogether {
        pages: BTreeMap::from([(page(0), key(1))]),
        none_left: true,
    }));
    let moved = |source, doc| LineNote::MovedTo {
        new: line(0),
        from: MovedFrom {
            old: line(1),
            doc,
            copied: BTreeMap::from([(line(1), TextHash::of("c"))]),
        },
        source,
        told: BTreeSet::from([TextHash::of("told")]),
    };
    let overruled = |what| LineNote::Overruled {
        line: line(0),
        what,
    };
    let lacking = |by| LineNote::Lacking {
        page: page(0),
        by,
        lines: lines(),
    };
    changes.push(RecordChange::Notes(vec![
        LineNote::PutBack {
            line: line(0),
            seen: TextHash::of("s"),
        },
        LineNote::OldTitle {
            page: page(0),
            title: "old".to_string(),
        },
        overruled(Overruled::Place),
        overruled(Overruled::Life),
        overruled(Overruled::OldText),
        lacking(None),
        lacking(Some(slot())),
        moved(SourceLeft::NotYet, StoreDoc::Global),
        moved(SourceLeft::Yes, StoreDoc::Layout),
        moved(SourceLeft::Yes, StoreDoc::Share("s".to_string())),
    ]));
    let row = |at, value: Option<&str>| {
        let fields = value.map(|v| (field(0), Value::DateTime(v.to_string())));
        RecordChange::Hidden(Hidden {
            line: line(0),
            fields: fields.into_iter().collect(),
            moved_off: Vec::new(),
            back: false,
            at: WallTime(at),
        })
    };
    let every_field = (0..FIELDS.len()).map(|i| (field(i), Value::Integer(1)));
    changes.push(RecordChange::Hidden(Hidden {
        line: line(1),
        fields: every_field.collect(),
        moved_off: vec![was],
        back: true,
        at: WallTime(0),
    }));
    let end_hidden = |at| RecordChange::EndHidden {
        line: line(0),
        at: WallTime(at),
    };
    let end = |p| RecordChange::End {
        file: key(0),
        page: page(p),
    };
    let synced = || {
        record(FileRecord {
            base: Base::Known {
                text: Arc::from(TEXTS[1]),
                stamp: None,
            },
            lines: BTreeMap::from([(line(0), LineMark::Copy)]),
            ..plain(0)
        })
    };
    let learns = |p, first_at: Option<&str>| {
        RecordChange::OtherMarks(OtherMarks {
            file: key(0),
            page: page(p),
            marks: BTreeMap::from([(line(0), LineMark::ReadOnly), (line(1), LineMark::NotOut)]),
            first_at: first_at.map(Arc::from),
        })
    };
    let kept = |saved, value: &str| {
        RecordChange::Kept(KeptRow {
            why: None,
            at: key(0),
            lost: vec![a_loss(value, LossKind::NoPlace)],
            may_be_in: None,
            saved: WallTime(saved),
            dismissed: false,
        })
    };
    let end_kept = |saved| RecordChange::EndKept {
        copy: key(0),
        saved: WallTime(saved),
    };
    let mut cases: Vec<Vec<RecordChange>> = changes.into_iter().map(|c| vec![c]).collect();
    cases.extend([
        vec![row(2, Some("new")), row(1, Some("late"))],
        vec![row(1, Some("old")), row(2, Some("new"))],
        vec![row(2, None), row(1, Some("late, with values"))],
        vec![row(2, Some("new")), end_hidden(1)],
        vec![row(2, Some("new")), end_hidden(2)],
        vec![record(plain(0)), end(1)],
        vec![record(plain(0)), end(0)],
        vec![kept(1, "one"), end_kept(1)],
        vec![kept(1, "one"), kept(2, "two"), end_kept(1)],
        vec![synced(), learns(0, None)],
        vec![synced(), learns(0, Some(TEXTS[1]))],
        vec![synced(), learns(0, Some(TEXTS[2]))],
        vec![synced(), learns(1, Some(TEXTS[1]))],
        vec![learns(0, None)],
    ]);
    let save = |change| Act::Save {
        changes: vec![change],
        stop: None,
    };
    // Half of the files are read since the join, and then the rest.
    let half = vec![save(synced()), Act::Joined, save(record(plain(1)))];
    let whole = [half.clone(), vec![save(RecordChange::JoinRead)]].concat();
    cases
        .into_iter()
        .map(|changes| {
            changes
                .into_iter()
                .map(|change| Act::Save {
                    changes: vec![change],
                    stop: None,
                })
                .collect()
        })
        .chain([half, whole])
        .collect()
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
    for acts in one_case_for_each_kind() {
        if let Err(e) = rt.block_on(run_starts(vec![acts.clone()])) {
            panic!("{e}\nthe fixed case {acts:#?}");
        }
    }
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
                                old_title: None,
                            },
                            _ => RecordChange::End {
                                file: file(i % n),
                                page: EntityUri::block(&format!("n{}", i % n)),
                            },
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
            prop_assert_eq!(&load(&rig).await?, &model);

            // A start without a change, then one after an edit in another page.
            let settled = |version: &str| -> Vec<RecordChange> {
                let record = |i: usize| {
                    RecordChange::Record(Arc::new(FileRecord {
                        file: file(i),
                        page: EntityUri::block(&format!("n{i}")),
                        base: Base::Known {
                            text: Arc::from(TEXTS[i % TEXTS.len()]),
                            stamp: None,
                        },
                        open_write: None,
                        store: Some(StoreVersion(version.into())),
                        ..shapes[i % shapes.len()].clone()
                    }))
                };
                (0..n).map(record).collect()
            };
            ended(rig.store().save(&settled("1")).await)?;
            for (version, statements) in [("1", 0), ("2", 2 * n)] {
                rig.reopen().await;
                load(&rig).await?;
                let before = rig.fs.writes.load(Ordering::Relaxed);
                ended(rig.store().save(&settled(version)).await)?;
                let writes = rig.fs.writes.load(Ordering::Relaxed);
                prop_assert_eq!(writes, before, "an equal base is written again");
                let cost = rig.store().cost_of_last_save().statements;
                prop_assert_eq!(cost, statements, "statements of version {}", version);
            }
            settled("2").iter().for_each(|c| model.apply(c));
            // The row still names a base that another program removed.
            let uri = EntityUri::file(file(0).as_str());
            let gone = rig
                .vault
                .path()
                .join(".holon/bases")
                .join(BaseSidecars::hash(uri.as_str()));
            std::fs::remove_file(&gone).expect("the base of the first file");
            ended(rig.store().save(&settled("2")).await)?;
            prop_assert!(gone.exists());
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

static OLD_ENDS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const OLD_NAMES: [&str; 8] = [
    "old files with a base",
    "old files with an intent",
    "old files without a page",
    "old files saved again",
    "old refusals that a new record ends",
    "old files whose page another file has",
    "old files that have the page before a path in front of them",
    "old files of a page without a saved text",
];

/// Each entry of the vault that is not Holon's own: its text, its time and
/// its file number.
fn vault_entries(vault: &Path) -> BTreeMap<PathBuf, (Option<Vec<u8>>, std::time::SystemTime, u64)> {
    use std::os::unix::fs::MetadataExt;
    let mut found = BTreeMap::new();
    let mut folders = vec![vault.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).expect("a folder of the vault") {
            let path = entry.expect("an entry").path();
            let name = path.file_name().expect("a name").to_string_lossy();
            if folder == vault && name.starts_with(".holon") {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path).expect("the entry");
            let text = if meta.is_dir() {
                folders.push(path.clone());
                None
            } else {
                Some(std::fs::read(&path).expect("the text"))
            };
            let modified = meta.modified().expect("the time");
            found.insert(path, (text, modified, meta.ino()));
        }
    }
    found
}

/// Rows and bases written by the code of today load as records whose new
/// fields are not known; the bases stay on the disk. Of the files that name one
/// page the first that has a base and no refusal has the record, else the
/// first; each other one is a file without a record, and is no damage. No page
/// file changes by the open, the load, a listing or a read.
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
            for k in KEYS {
                let path = rig.vault.path().join(k);
                std::fs::create_dir_all(path.parent().expect("a folder")).expect("the folder");
                std::fs::write(&path, format!("* the page {k}\n")).expect("the page");
            }
            let pages = vault_entries(rig.vault.path());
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
            let found = load(&rig).await?;
            let disk = DiskFiles::open(
                &rig.vault.path().canonicalize().expect("the vault"),
                ["org"],
            );
            let listing = disk.list(&Scope::Vault, None).await.expect("list");
            prop_assert_eq!(listing.files.len(), KEYS.len());
            for k in 0..KEYS.len() {
                let seen = disk.read(&key(k)).await;
                prop_assert!(matches!(seen, DiskSeen::Text(_)), "{seen:?}");
            }
            prop_assert_eq!(vault_entries(rig.vault.path()), pages);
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
                    None => {
                        OLD_ENDS[7].fetch_add(1, Ordering::Relaxed);
                        prop_assert!(
                            matches!(&r.base, Base::NotKnown(why) if !why.0.is_empty()),
                            "a page's file without a saved text: {:?}",
                            r.base
                        );
                    }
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
                prop_assert_eq!(&r.owes, &owed_from(&r.base));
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
                    old_title: None,
                },
                RecordChange::Mark {
                    file: key(2),
                    text: TakenText::NotKnown,
                    old_title: None,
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

// ---- lines that two files of the version before have ----

const OLD_LINES: usize = 4;

/// The vault at its last stop: which files name a line, and where Holon has it.
#[derive(Debug, Clone)]
struct OldLines {
    /// Per file of [`KEYS`], with the page of the same number.
    files: [OldText; KEYS.len()],
    /// Page 3 has no file.
    homes: [Option<OldHome>; OLD_LINES],
}

#[derive(Debug, Clone)]
struct OldText {
    names: BTreeSet<usize>,
    lost: bool,
    refusal: bool,
    /// The first start of today saved this file, then it stopped.
    taken_in: bool,
}

#[derive(Debug, Clone, Copy)]
enum OldHome {
    Page(usize),
    /// Below a line with a smaller number.
    Below(usize),
}

impl OldLines {
    fn page_of(&self, line: usize) -> Option<usize> {
        match self.homes[line]? {
            OldHome::Page(page) => Some(page),
            OldHome::Below(above) => self.page_of(above),
        }
    }

    /// The lines of this file that are copies of a line of another file.
    fn copies(&self, file: usize) -> BTreeSet<usize> {
        let own = &self.files[file];
        let is_copy = |line: &usize| {
            let Some(home) = self.page_of(*line).filter(|home| *home != file) else {
                return false;
            };
            (self.files.get(home)).is_some_and(|other| other.lost || other.names.contains(line))
        };
        if own.lost {
            BTreeSet::new()
        } else {
            own.names.iter().copied().filter(is_copy).collect()
        }
    }
}

fn old_lines() -> impl Strategy<Value = OldLines> {
    let text = || {
        (
            prop::collection::btree_set(0..OLD_LINES, 0..=OLD_LINES),
            prop::bool::weighted(0.2),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(names, lost, refusal, taken_in)| OldText {
                names,
                lost,
                refusal,
                taken_in,
            })
    };
    let home = |line: usize| {
        let page = (0..=KEYS.len()).prop_map(OldHome::Page);
        let place = if line == 0 {
            page.boxed()
        } else {
            prop_oneof![page, (0..line).prop_map(OldHome::Below)].boxed()
        };
        prop::option::weighted(0.8, place)
    };
    (
        [text(), text(), text()],
        [home(0), home(1), home(2), home(3)],
    )
        .prop_map(|(files, homes)| {
            let mut old = OldLines { files, homes };
            // The store refuses a line whose parent it does not have.
            for line in 0..OLD_LINES {
                if old.page_of(line).is_none() {
                    old.homes[line] = None;
                }
            }
            old
        })
}

/// A line with a child, copied from the first file into the second one.
fn a_copied_section() -> OldLines {
    let text = |names: &[usize]| OldText {
        names: names.iter().copied().collect(),
        lost: false,
        refusal: false,
        taken_in: false,
    };
    OldLines {
        files: [text(&[0, 1]), text(&[0, 1, 2]), text(&[])],
        homes: [
            Some(OldHome::Page(0)),
            Some(OldHome::Below(0)),
            Some(OldHome::Page(1)),
            None,
        ],
    }
}

/// The same section in each of the three files.
fn a_section_copied_twice() -> OldLines {
    let mut old = a_copied_section();
    old.files[2] = old.files[0].clone();
    old
}

/// Holon moved line 0 onto page 1, and stopped before it wrote a file.
fn a_moved_line() -> OldLines {
    let mut old = a_copied_section();
    old.files[1].names = BTreeSet::from([2]);
    old.homes[0] = Some(OldHome::Page(1));
    old
}

/// Two files still name the section, and Holon has neither of its lines.
fn a_deleted_section() -> OldLines {
    let mut old = a_copied_section();
    old.homes[0] = None;
    old.homes[1] = None;
    old
}

async fn write_homes(rig: &Rig, old: &OldLines) {
    let top = "sentinel:no_parent".to_string();
    let mut rows = vec![(top.clone(), top.clone())];
    rows.extend((0..=KEYS.len()).map(|p| (page(p).to_string(), top.clone())));
    rows.extend(old.homes.iter().enumerate().filter_map(|(i, home)| {
        let parent = match (*home)? {
            OldHome::Page(p) => page(p),
            OldHome::Below(above) => line(above),
        };
        Some((line(i).to_string(), parent.to_string()))
    }));
    let insert = |(id, parent)| {
        (
            "INSERT INTO block_raw (id, parent_id) VALUES (?, ?)".to_string(),
            vec![turso::Value::Text(id), turso::Value::Text(parent)],
        )
    };
    rig.handle()
        .transaction(rows.into_iter().map(insert).collect())
        .await
        .expect("the lines of Holon");
}

static COPY_ENDS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
const COPY_NAMES: [&str; 8] = [
    "copied lines",
    "copied lines whose first file is refused",
    "copied lines whose first file has no known text",
    "copied lines whose first file is taken in",
    "lines that Holon moved to a file without them",
    "copied lines below another line",
    "copied lines with a copied line above them",
    "copied lines that three files name",
];

/// A line that the version before left in two files is a copy in the one whose
/// page does not have it. One that Holon moved to a page whose file does not
/// have it yet is no copy. No order of the take-in changes it.
#[test]
fn a_line_in_two_files_of_the_version_before_is_a_copy() {
    let rt = runtime();
    let config = Config {
        cases: cases(512),
        failure_persistence: None,
        ..Config::default()
    };
    let judge = |old: OldLines| -> TestCaseResult {
        rt.block_on(async {
            let mut rig = Rig::new().await;
            for (i, f) in old.files.iter().enumerate() {
                let line = |n: &usize| format!("* text {n}\n:PROPERTIES:\n:ID: l{n}\n:END:\n");
                let lines: String = f.names.iter().map(line).collect();
                let text = format!("#+ID: p{i}\n{lines}");
                let row = OldFile {
                    key: i,
                    page: Some(i),
                    base: Some(text.leak()),
                    read_only: Vec::new(),
                    refusal: f.refusal,
                    intent: None,
                };
                write_old(&rig, &row).await;
                if f.lost {
                    let uri = EntityUri::file(KEYS[i]);
                    let bases = rig.vault.path().join(".holon/bases");
                    std::fs::remove_file(bases.join(BaseSidecars::hash(uri.as_str())))
                        .expect("the base");
                }
            }
            write_homes(&rig, &old).await;
            rig.reopen().await;
            let mut found = load(&rig).await?;
            for (i, f) in old.files.iter().enumerate() {
                let copies = old.copies(i);
                let marks: BTreeMap<_, _> = (copies.iter())
                    .map(|l| (line(*l), LineMark::Copy))
                    .collect();
                prop_assert_eq!(&found.files[&key(i)].lines, &marks, "{}", KEYS[i]);
                for l in &copies {
                    let home = &old.files[old.page_of(*l).expect("a copy has a home")];
                    let below = matches!(old.homes[*l], Some(OldHome::Below(_)));
                    let part =
                        matches!(old.homes[*l], Some(OldHome::Below(l)) if copies.contains(&l));
                    let three = old.files.iter().all(|f| !f.lost && f.names.contains(l));
                    let ends = [
                        true,
                        home.refusal,
                        home.lost,
                        home.taken_in,
                        false,
                        below,
                        part,
                        three,
                    ];
                    for (count, end) in COPY_ENDS.iter().zip(ends) {
                        count.fetch_add(u64::from(end), Ordering::Relaxed);
                    }
                }
                let moved = |l: &&usize| {
                    !f.lost
                        && !copies.contains(*l)
                        && old.page_of(**l).is_some_and(|p| p != i && p < KEYS.len())
                };
                let moved = f.names.iter().filter(moved).count();
                COPY_ENDS[4].fetch_add(moved as u64, Ordering::Relaxed);
            }
            let taken_in: Vec<_> = (old.files.iter().enumerate())
                .filter(|(_, f)| f.taken_in)
                .map(|(i, _)| RecordChange::Record(Arc::new(found.files[&key(i)].clone())))
                .collect();
            taken_in.iter().for_each(|c| found.apply(c));
            rig.store()
                .save(&taken_in)
                .await
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            rig.reopen().await;
            prop_assert_eq!(load(&rig).await?, found);
            Ok(())
        })
    };
    for fixed in [
        a_copied_section(),
        a_section_copied_twice(),
        a_moved_line(),
        a_deleted_section(),
    ] {
        judge(fixed.clone()).unwrap_or_else(|e| panic!("{e}: {fixed:?}"));
    }
    if let Err(e) = run_side_by_side(config, old_lines, judge) {
        panic!("{e}");
    }
    print_and_check_counts(&COPY_NAMES, &COPY_ENDS);
}

// ---- code blocks without an id that the version before knew ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OldRow {
    Here,
    OnOtherPage,
    Gone,
}

#[derive(Debug, Clone)]
struct OldCode {
    own_id: bool,
    /// Blocks can have equal texts.
    text: usize,
    row: OldRow,
}

#[derive(Debug, Clone)]
struct OldSection {
    named: bool,
    image: bool,
    codes: Vec<OldCode>,
}

#[derive(Debug, Clone)]
struct OldPage {
    key: usize,
    /// The file names its page.
    named: bool,
    /// The first one stands above each headline.
    sections: Vec<OldSection>,
}

/// A code block whose text shows no id.
struct Unnamed {
    /// The id that the version before gave it, when it is known.
    id: Option<LineId>,
    text: String,
    row: OldRow,
}

impl OldPage {
    /// The text, the rows and the code blocks without an id, in their order.
    fn made(&self) -> (String, Vec<(EntityUri, EntityUri)>, Vec<Unnamed>) {
        let (own, other) = (page(self.key), page((self.key + 1) % KEYS.len()));
        let mut text = if self.named {
            format!("#+ID: p{}\n", self.key)
        } else {
            String::new()
        };
        let (mut rows, mut unnamed) = (Vec::new(), Vec::new());
        for (s, section) in self.sections.iter().enumerate() {
            let (above, home) = if s == 0 {
                let path = KEYS[self.key].to_string();
                let above = if self.named {
                    own.id().to_string()
                } else {
                    path
                };
                (Some(above), own.clone())
            } else {
                text.push_str(&format!("* head {s}\n"));
                if section.named {
                    text.push_str(&format!(":PROPERTIES:\n:ID: h{s}\n:END:\n"));
                }
                let head = EntityUri::block(&format!("h{s}"));
                rows.push((head.clone(), own.clone()));
                (section.named.then(|| format!("h{s}")), head)
            };
            for (n, code) in section.codes.iter().enumerate() {
                let body = format!("x = {}", code.text);
                let own_id = format!("c{s}-{n}");
                let shown = if code.own_id {
                    format!(" :id {own_id}")
                } else {
                    String::new()
                };
                text.push_str(&format!("#+BEGIN_SRC python{shown}\n{body}\n#+END_SRC\n"));
                let by_place = above.as_ref().map(|above| format!("{above}::src::{n}"));
                let id = if code.own_id { Some(own_id) } else { by_place };
                let id = id.map(|id| EntityUri::block(&id));
                let parent = match code.row {
                    OldRow::Here => Some(home.clone()),
                    OldRow::OnOtherPage => Some(other.clone()),
                    OldRow::Gone => None,
                };
                rows.extend(id.clone().zip(parent));
                if !code.own_id {
                    unnamed.push(Unnamed {
                        id,
                        text: body,
                        row: code.row,
                    });
                }
            }
            if section.image {
                text.push_str("[[file:a.png]]\n");
            }
        }
        (text, rows, unnamed)
    }
}

fn old_page() -> impl Strategy<Value = OldPage> {
    let row = prop_oneof![
        4 => Just(OldRow::Here),
        1 => Just(OldRow::OnOtherPage),
        1 => Just(OldRow::Gone),
    ];
    let code = (prop::bool::weighted(0.3), 0usize..2, row)
        .prop_map(|(own_id, text, row)| OldCode { own_id, text, row });
    let codes = prop::collection::vec(code, 0..4);
    let section =
        (prop::bool::weighted(0.8), any::<bool>(), codes).prop_map(|(named, image, codes)| {
            OldSection {
                named,
                image,
                codes,
            }
        });
    let sections = prop::collection::vec(section, 1..4);
    (0..KEYS.len(), prop::bool::weighted(0.8), sections).prop_map(|(key, named, sections)| {
        OldPage {
            key,
            named,
            sections,
        }
    })
}

static CODE_ENDS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const CODE_NAMES: [&str; 7] = [
    "code blocks that keep the id of their row",
    "code blocks that keep it beside an equal one",
    "code blocks that keep it in a file without a page id",
    "code blocks that keep it behind another one",
    "code blocks whose row is on another page",
    "code blocks without a row",
    "code blocks below a headline without an id",
];

/// The version before gave a code block without an id the one of its place, and
/// its store has the block below that id. The record says so, but only for a
/// row that the page has. A record of this version keeps what it says.
#[test]
fn a_code_block_without_an_id_keeps_the_one_of_the_version_before() {
    let rt = runtime();
    let config = Config {
        cases: cases(256),
        failure_persistence: None,
        ..Config::default()
    };
    let judge = |old: OldPage| -> TestCaseResult {
        rt.block_on(async {
            let (text, rows, unnamed) = old.made();
            let mut rig = Rig::new().await;
            for i in 0..KEYS.len() {
                let base: &'static str = if i == old.key {
                    text.clone().leak()
                } else {
                    ""
                };
                let row = OldFile {
                    key: i,
                    page: Some(i),
                    base: Some(base),
                    read_only: Vec::new(),
                    refusal: false,
                    intent: None,
                };
                write_old(&rig, &row).await;
            }
            let top = "sentinel:no_parent".to_string();
            let pages = (0..KEYS.len()).map(|p| (page(p).to_string(), top.clone()));
            let lines = rows.iter().map(|(id, up)| (id.to_string(), up.to_string()));
            let insert = |(id, parent)| {
                (
                    "INSERT INTO block_raw (id, parent_id) VALUES (?, ?)".to_string(),
                    vec![turso::Value::Text(id), turso::Value::Text(parent)],
                )
            };
            let all = std::iter::once((top.clone(), top.clone()));
            rig.handle()
                .transaction(all.chain(pages).chain(lines).map(insert).collect())
                .await
                .expect("the lines of Holon");
            rig.reopen().await;
            let mut found = load(&rig).await?;

            let k = key(old.key);
            let parsed = OrgFormat::default().parse(&k, &text);
            let parsed = parsed.map_err(|why| TestCaseError::fail(why.0))?;
            let places: Vec<&LineId> = (parsed.blocks.iter())
                .map(|b| &b.block)
                .filter(|b| b.content_type == ContentType::Source)
                .map(|b| &b.id)
                .filter(|id| parsed.without_id.contains(*id))
                .collect();
            prop_assert_eq!(places.len(), unnamed.len(), "{}", text);
            let expected: Vec<NewId> = (places.iter().zip(&unnamed))
                .filter(|(_, code)| code.row == OldRow::Here)
                .filter_map(|(place, code)| {
                    Some(NewId {
                        place: (*place).clone(),
                        id: code.id.clone()?,
                        text: TextHash::of(&code.text),
                    })
                })
                .collect();
            prop_assert_eq!(&found.files[&k].new_ids, &expected, "{}", text);

            for code in &unnamed {
                let kept = code.id.is_some() && code.row == OldRow::Here;
                let equal = unnamed.iter().filter(|c| c.text == code.text).count() > 1;
                let is_first = |id: &LineId| id.id().ends_with("::src::0");
                let ends = [
                    kept,
                    kept && equal,
                    kept && !old.named,
                    kept && !code.id.as_ref().is_some_and(is_first),
                    code.id.is_some() && code.row == OldRow::OnOtherPage,
                    code.id.is_some() && code.row == OldRow::Gone,
                    code.id.is_none(),
                ];
                for (count, end) in CODE_ENDS.iter().zip(ends) {
                    count.fetch_add(u64::from(end), Ordering::Relaxed);
                }
            }

            let mut ours = found.files[&k].clone();
            ours.new_ids.clear();
            let ours = [RecordChange::Record(Arc::new(ours))];
            found.apply(&ours[0]);
            rig.store()
                .save(&ours)
                .await
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            rig.reopen().await;
            prop_assert_eq!(load(&rig).await?, found);
            Ok(())
        })
    };
    if let Err(e) = run_side_by_side(config, old_page, judge) {
        panic!("{e}");
    }
    print_and_check_counts(&CODE_NAMES, &CODE_ENDS);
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
        Some(FileChange::Move { .. }) => unreachable!("not drawn"),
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
        Some(FileChange::Move { .. }) => unreachable!("not drawn"),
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
                                    young: true,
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
                    let end = RecordChange::End {
                        file: slot.file.clone(),
                        page: model.files[&slot.file].page.clone(),
                    };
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
                            1 => "\"being_taken_in\":{\"Known\":7},".to_string(),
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
                let of_damage = match damage {
                    Damage::PageOfTwoFiles if !other_has_the_page => 0,
                    _ => damage.rows_told(),
                };
                let rows_told = of_damage + usize::from(twice);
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
                        base_young: true,
                        base_file: None,
                        old_title: None,
                        folder: None,
                        home_unread: false,
                        store: None,
                        stored: None,
                        paired: false,
                        format: None,
                        saved: None,
                        over: BTreeMap::new(),
                        being_taken_in: Some(TakenText::NotKnown),
                        open_write: None,
                        lines: BTreeMap::new(),
                        new_ids: Vec::new(),
                        refusal: None,
                        waits: Vec::new(),
                        owes: BTreeSet::new(),
                    };
                    let base_before = |k: &FileKey| match how {
                        0 => base_of(k),
                        _ => Ok(Base::Known {
                            text: Arc::from(OF_THE_VERSION_BEFORE),
                            stamp: None,
                        }),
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
                            r.base = base_before(&other)?;
                            r.owes = owed_from(&r.base);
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
                                (Damage::OlderVersionWrote, _) => base_before(&k)?,
                                (_, Base::Known { text, .. }) => Base::Known {
                                    text: text.clone(),
                                    stamp: None,
                                },
                                _ => base_of(&k)?,
                            };
                            r.owes = owed_from(&r.base);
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
                    let lost = lost_names(&loaded);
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
                        old_title: None,
                    };
                    ended(rig.store().save(std::slice::from_ref(&mark)).await)?;
                    rig.reopen().await;
                    let loaded = load(&rig).await?;
                    let loads = 1 + usize::from(load_first);
                    let told = if load_first { 0 } else { rows_told };
                    prop_assert_eq!(loaded.damaged.len(), told, "{:?}", loaded.damaged);
                    let lost = lost_names(&loaded);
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
                    prop_assert_eq!(&lost_names(&loaded), &lost_slot(&expect));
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
                                names: BTreeSet::new(),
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
                        whole.push(RecordChange::End {
                            file: other,
                            page: r0_page.clone(),
                        });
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
        ("file_hidden", "line, row"),
        ("file_kept", "at, row"),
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

static NEWER_ENDS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
const NEWER_NAMES: [&str; 7] = [
    "newer rows of a file",
    "newer rows of a slot",
    "newer rows of a page without a file",
    "newer rows of a deleted line",
    "newer rows of a kept copy",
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
        (hidden(), kept()),
        prop::collection::vec(note(), 0..3),
        0usize..6,
        (any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()),
    );
    let result = runner.run(
        &draw,
        |(
            (r0, r1),
            slot,
            no_file,
            (hidden, kept),
            notes,
            at,
            (other_shape, damaged, load_first, no_state),
        )| {
            rt.block_on(async {
                let mut rig = Rig::new().await;
                write_files(&rig);
                let changes = [
                    RecordChange::Record(Arc::new(r0)),
                    RecordChange::Record(Arc::new(r1.clone())),
                    RecordChange::Slot(slot),
                    RecordChange::NoFile(no_file),
                    RecordChange::Hidden(hidden),
                    RecordChange::Kept(kept),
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
                    ("file_hidden", "row"),
                    ("file_kept", "row"),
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
                if at == tables.len() {
                    std::fs::write(&path, newer(&notes_before)).expect("newer notes");
                } else if damaged {
                    std::fs::write(&path, "[{").expect("damaged notes");
                }
                let aside = tempfile::tempdir().expect("a folder beside");
                if no_state {
                    std::fs::rename(holon_dir(&rig), aside.path().join("x")).expect("away");
                    NEWER_ENDS[6].fetch_add(1, Ordering::Relaxed);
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

fn lost_names(loaded: &Loaded) -> Vec<SlotName> {
    loaded.lost_slots.iter().map(|s| s.name.clone()).collect()
}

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
        .chain(l.lost_slots.iter().map(|s| &s.name))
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
                        names: BTreeSet::new(),
                        page: None,
                    })
                }
                SlotPlace::Wait => {
                    r.waits = vec![Wait {
                        row: Row::Slot(holder),
                        held: Held::Nothing,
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

/// A row of any table that lacks one of its keys is damaged: no key reads as an
/// empty value. A row that is older than a key loads whole, and its value is
/// not known.
#[test]
fn a_row_that_lacks_a_key_is_damaged() {
    const ROWS: [(&str, &str, &str); 5] = [
        ("file_sync", "record", "$.row.Record"),
        ("file_slot", "row", "$.row"),
        ("file_no_file", "row", "$.row"),
        ("file_hidden", "row", "$.row"),
        ("file_kept", "row", "$.row"),
    ];
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(8),
        failure_persistence: None,
        ..Config::default()
    });
    let rows = (record(0), slot_row(), no_file(), hidden(), kept());
    let result = runner.run(&rows, |(r, slot, no_file, hidden, kept_row)| {
        rt.block_on(async {
            let mut rig = Rig::new().await;
            let whole = [
                RecordChange::Record(Arc::new(r)),
                RecordChange::Slot(slot),
                RecordChange::NoFile(no_file),
                RecordChange::Hidden(hidden),
                RecordChange::Kept(kept_row.clone()),
            ];
            for (table, col, root) in ROWS {
                ended(rig.store().save(&whole).await)?;
                let rows = rig
                    .handle()
                    .query_positional(&format!("SELECT {col} FROM {table}"), Vec::new())
                    .await
                    .expect("the saved row");
                let Some(Value::String(json)) = rows[0].get(col) else {
                    panic!("{table} has no row: {rows:?}");
                };
                let json: serde_json::Value = serde_json::from_str(json).expect("json");
                let row = json.pointer(&root[1..].replace('.', "/")).expect("a row");
                for lacks in row.as_object().expect("an object").keys() {
                    ended(rig.store().save(&whole).await)?;
                    let sql =
                        format!("UPDATE {table} SET {col} = json_remove({col}, '{root}.{lacks}')");
                    rig.handle()
                        .transaction(vec![(sql, Vec::new())])
                        .await
                        .expect("take the key out");
                    rig.reopen().await;
                    let loaded = rig
                        .store()
                        .load()
                        .await
                        .map_err(|e| TestCaseError::fail(format!("the load stopped: {e}")))?;
                    let told = match table {
                        "file_sync" => {
                            matches!(loaded.files[0].base, Base::NotKnown(_))
                                && !loaded.files[0].paired
                                || lacks == "base_young" && loaded.files[0].base_young
                                || lacks == "folder" && loaded.files[0].folder.is_none()
                        }
                        "file_kept" if lacks == "line" => {
                            let mut older = kept_row.clone();
                            if let Some((_, WhyKept::SameWord(line))) = &mut older.why {
                                *line = None;
                            }
                            loaded.damaged.is_empty() && loaded.kept == [older]
                        }
                        _ => loaded.damaged.len() == 1,
                    };
                    prop_assert!(told, "{table} without {lacks}: {loaded:#?}");
                }
            }
            Ok(())
        })
    });
    if let Err(e) = result {
        panic!("{e}");
    }
}

/// After a save that failed, the next one reads the rows again. One of them is
/// damaged by then: the save works, each other row stays, and a load tells the
/// damaged one.
#[test]
fn a_save_after_a_failed_one_leaves_out_a_damaged_row() {
    const TABLES: [&str; 4] = ["file_slot", "file_no_file", "file_hidden", "file_kept"];
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(8),
        failure_persistence: None,
        ..Config::default()
    });
    let rows = (record(0), slot_row(), no_file(), hidden(), kept());
    let result = runner.run(&rows, |(r, slot, no_file, hidden, kept)| {
        rt.block_on(async {
            for table in TABLES {
                let mut rig = Rig::new().await;
                let record = [RecordChange::Record(Arc::new(r.clone()))];
                let whole = [
                    record[0].clone(),
                    RecordChange::Slot(slot.clone()),
                    RecordChange::NoFile(no_file.clone()),
                    RecordChange::Hidden(hidden.clone()),
                    RecordChange::Kept(kept.clone()),
                ];
                ended(rig.store().save(&whole).await)?;
                rig.reopen().await;
                let mut good = rig.store().load().await.expect("a load of whole rows");
                prop_assert!(good.damaged.is_empty(), "{good:#?}");
                rig.store().stop_before_step(Some(0));
                prop_assert!(rig.store().save(&record).await.is_err(), "no stop");
                rig.store().stop_before_step(None);
                rig.handle()
                    .transaction(vec![(format!("UPDATE {table} SET row = 'x'"), Vec::new())])
                    .await
                    .expect("damage the row");
                ended(rig.store().save(&record).await)?;
                rig.reopen().await;
                let mut now = rig
                    .store()
                    .load()
                    .await
                    .expect("a load beside a damaged row");
                prop_assert_eq!(std::mem::take(&mut now.damaged).len(), 1, "{}", table);
                match table {
                    "file_slot" => good.slots.clear(),
                    "file_no_file" => good.no_file.clear(),
                    "file_hidden" => good.hidden.clear(),
                    _ => good.kept.clear(),
                }
                prop_assert_eq!(now, good, "{}", table);
            }
            Ok(())
        })
    });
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
                    let second = rig
                        .store()
                        .save(&[RecordChange::End {
                            file: key(1),
                            page: page(1),
                        }])
                        .await;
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
                        // As a Holon before the new file sync wrote it.
                        let put_back =
                            "356204fe1937904cf63fd4ef52c19edaebc3f49b205cbec09eca08da0bbb063c";
                        let old = serde_json::json!([{
                            "block": line(1).to_string(),
                            "root": line(0).to_string(),
                            "file": "a.org",
                            "copy_files": ["d/b.org"],
                            "put_back": put_back,
                        }]);
                        let old_dir = root.canonicalize().expect("the vault").join(".loro");
                        std::fs::create_dir_all(&old_dir).expect("the folder of the notes");
                        std::fs::write(old_dir.join("undone-deletions.json"), old.to_string())
                            .expect("the old notes");
                        let bytes: [u8; 32] = hex::decode(put_back)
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
                    lost_names(&loaded).into_iter().map(|s| s.0).collect();
                for slot in &loaded.lost_slots {
                    let there = std::fs::read_to_string(root.join(&slot.name.0)).expect("a slot");
                    prop_assert!(
                        matches!(&slot.now, DiskSeen::Text(s) if *s.text == *there),
                        "{slot:?}"
                    );
                }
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
                        lost_names(&again).into_iter().map(|s| s.0).collect();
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

/// Where the text of a lost slot comes from.
#[derive(Debug, Clone, Copy)]
enum SlotHas {
    BaseOf(usize),
    /// The base of a file and an edit that no sync saw.
    EditOf(usize),
    Other,
}

const LOST_BASE_NAMES: [&str; 5] = [
    "bases that a lost slot gave back",
    "bases that no slot has",
    "slots with a text that no sync had",
    "bases in a slot beside an open write without its text",
    "bases that stood",
];
static LOST_BASES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// An older database names bases whose texts went. A base is known again when a
/// lost slot has exactly its text, and stays known when the slot is gone. Each
/// slot is still told with its text, and a text that only looks like a base
/// makes none known.
#[test]
fn a_base_whose_text_stands_in_a_lost_slot_is_known() {
    let rt = runtime();
    let mut runner = TestRunner::new(Config {
        cases: cases(256),
        failure_persistence: None,
        ..Config::default()
    });
    let slot_has = prop_oneof![
        3 => (0usize..2).prop_map(SlotHas::BaseOf),
        1 => (0usize..2).prop_map(SlotHas::EditOf),
        1 => Just(SlotHas::Other),
    ];
    let draw = (
        (record(0), record(1)),
        prop::collection::vec((any::<bool>(), any::<bool>()), 2),
        prop::collection::vec(slot_has, 0..4),
    );
    let result = runner.run(&draw, |((a, b), goes, slots)| {
        rt.block_on(async {
            let mut rig = Rig::new().await;
            let root = rig.vault.path().to_path_buf();
            let records = [record_with_words(a), record_with_words(b)];
            let changes: Vec<_> = records
                .iter()
                .map(|r| RecordChange::Record(Arc::new(r.clone())))
                .collect();
            ended(rig.store().save(&changes).await)?;
            let mut lost_write = [false; 2];
            for (i, (base_goes, write_goes)) in goes.iter().enumerate() {
                for (goes, intent) in [(*base_goes, false), (*write_goes, true)] {
                    let path = base_file(&rig, KEYS[i], intent);
                    if goes && path.exists() {
                        std::fs::remove_file(path).expect("remove a text");
                        lost_write[i] |= intent;
                    }
                }
            }
            let mut texts = BTreeMap::new();
            for (n, has) in slots.iter().enumerate() {
                let text = match has {
                    SlotHas::BaseOf(i) => text_of(&records[*i].base),
                    SlotHas::EditOf(i) => {
                        text_of(&records[*i].base).map(|t| format!("{t}* not saved\n"))
                    }
                    SlotHas::Other => None,
                };
                let text = text.unwrap_or_else(|| "* not saved\n".to_string());
                let name = format!(".holon/slots/k.{}", n + SLOTS.len());
                let path = root.join(&name);
                std::fs::create_dir_all(path.parent().expect("a folder")).expect("the slots");
                std::fs::write(path, &text).expect("a slot");
                texts.insert(name, text);
            }
            let is_known = |i: usize| {
                let base = text_of(&records[i].base);
                let has = base.is_some_and(|base| !goes[i].0 || texts.values().any(|t| *t == base));
                has && !lost_write[i]
            };
            let known = [is_known(0), is_known(1)];
            for slots_stand in [true, false] {
                rig.reopen().await;
                let loaded = rig
                    .store()
                    .load()
                    .await
                    .map_err(|e| TestCaseError::fail(format!("load: {e}")))?;
                let told: BTreeMap<String, String> = loaded
                    .lost_slots
                    .iter()
                    .map(|slot| match &slot.now {
                        DiskSeen::Text(shown) => (slot.name.0.clone(), shown.text.to_string()),
                        other => panic!("a slot with a text reads as {other:?}"),
                    })
                    .collect();
                prop_assert_eq!(
                    &told,
                    &if slots_stand {
                        texts.clone()
                    } else {
                        BTreeMap::new()
                    }
                );
                for (i, saved) in records.iter().enumerate() {
                    let now = loaded.files.iter().find(|r| r.file == saved.file);
                    let now = now.expect("a record of each file");
                    if known[i] {
                        prop_assert_eq!(now, saved);
                    } else if saved.base != Base::None || lost_write[i] {
                        prop_assert!(matches!(now.base, Base::NotKnown(_)), "{:?}", now.base);
                    } else {
                        prop_assert_eq!(&now.base, &Base::None);
                    }
                }
                for name in texts.keys().filter(|_| slots_stand) {
                    std::fs::remove_file(root.join(name)).expect("the slot goes");
                }
            }
            let count = |i: usize, n: usize| LOST_BASES[i].fetch_add(n as u64, Ordering::Relaxed);
            for (i, saved) in records.iter().enumerate() {
                let Some(base) = text_of(&saved.base) else {
                    continue;
                };
                let in_slot = texts.values().any(|t| *t == base);
                match (goes[i].0, in_slot, lost_write[i]) {
                    (true, true, false) => count(0, 1),
                    (true, false, _) => count(1, 1),
                    (true, true, true) => count(3, 1),
                    (false, _, _) => count(4, 1),
                };
            }
            count(
                2,
                texts
                    .values()
                    .filter(|t| t.ends_with("* not saved\n"))
                    .count(),
            );
            Ok(())
        })
    });
    if let Err(e) = result {
        panic!("{e}");
    }
    print_and_check_counts(&LOST_BASE_NAMES, &LOST_BASES);
}
