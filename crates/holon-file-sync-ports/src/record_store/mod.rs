//! [`RecordStore`]: the records of the file sync in SQL, their texts in
//! `.holon/bases/`.
//!
//! A text is named in a row by its hash ([`BaseSidecars::hash`]), and counts
//! only when its bytes have that hash. A save writes each text of the changed
//! rows before the transaction under a name made of its owner and its hash, so
//! that the rows before the save and the rows after it both find their texts.
//! After the commit the base goes to `<key>` and the new text of an open write
//! to `<key>.intent`, as before, and the copies that no row names are removed.
//! While the base of an owner is not known, no text of it is removed.
//!
//! A `file_sync` row is a whole record. The `file` row beside it is a copy for
//! other readers; one that says something else is from a version of Holon that
//! does not know `file_sync`, and then only the `file` row counts. Which of two
//! such files has a line as a copy tells the page of the line in `block_raw`.
//!
//! A load or a save takes its turn at its first poll and then runs to its end,
//! also when the caller drops its future. One that waits too long for its turn
//! is an error and does nothing.
//!
//! The notes live in `.loro/undone-deletions.json`, because the database is
//! rebuilt from the files. The folder `.holon/` is the mark of the vault: only
//! a load makes it, and a save without it writes nothing.

mod json;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use holon_api::EntityUri;
use holon_api::StorageEntity;
use holon_api::Value;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::format::Format;
use holon_file_sync::format::FormatVersion;
use holon_file_sync::record::Base;
use holon_file_sync::record::Cause;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::GoneTogether;
use holon_file_sync::record::Hidden;
use holon_file_sync::record::KeptRow;
use holon_file_sync::record::LineMark;
use holon_file_sync::record::LineNote;
use holon_file_sync::record::Loaded;
use holon_file_sync::record::LostSlot;
use holon_file_sync::record::NoFile;
use holon_file_sync::record::OpenWrite;
use holon_file_sync::record::OtherMarks;
use holon_file_sync::record::Owed;
use holon_file_sync::record::RecordChange;
use holon_file_sync::record::RecordError;
use holon_file_sync::record::RecordPort;
use holon_file_sync::record::Refusal;
use holon_file_sync::record::SlotRow;
use holon_file_sync::record::TakenText;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Shown;
use holon_file_sync::types::WallTime;
use holon_filesystem::File;
use holon_filesystem::FileSystem;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_filesystem::fs_port::atomic_temp_target;
use holon_filesystem::fs_port::write_durable_blocking;
use holon_filesystem::state_dir::EntryKind;
use holon_filesystem::state_dir::StateDir;
use holon_filesystem::state_dir::VAULT_STATE_DIR;
use holon_filesystem::state_dir::is_not_real;
use holon_filesystem::undone_deletions_file;
use holon_turso::turso::DbHandle;
use json::*;
use tokio::sync::oneshot;

use crate::adapters::org::OrgFormat;
use crate::adapters::org::is_org;

/// The tables of the records that the `file` table of today does not have.
pub const RECORD_TABLES: [&str; 7] = [
    "CREATE TABLE IF NOT EXISTS file_sync (id TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS file_slot (name TEXT PRIMARY KEY NOT NULL, \
     row TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS file_no_file (page TEXT PRIMARY KEY NOT NULL, row TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS file_hidden (line TEXT PRIMARY KEY NOT NULL, row TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS file_kept (at TEXT PRIMARY KEY NOT NULL, row TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS file_gone_together (one INTEGER PRIMARY KEY NOT NULL, \
     row TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS file_joined (one INTEGER PRIMARY KEY NOT NULL)",
];

/// How long a load or a save waits for the ones before it. The core sends the
/// next one while a hanging one is still there.
const TURN_LIMIT: Duration = Duration::from_secs(60);

/// The step of a save or of a load before which
/// [`RecordStore::stop_before_step`] stops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    WriteText,
    WriteNotes,
    Commit,
    AfterCommit,
    Sweep,
    LostSlots,
    NotesAside,
    RemoveRows,
}

/// For tests: the next save or load waits before its step `before` until `go`
/// ends.
pub struct Pause {
    pub before: usize,
    pub reached: oneshot::Sender<()>,
    pub go: oneshot::Receiver<()>,
}

/// What a save did for its changes. Without a memory of the rows it reads all
/// of them again, and they count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveCost {
    pub statements: usize,
    pub records: usize,
}

pub struct RecordStore {
    inner: Arc<Inner>,
    turn: Arc<tokio::sync::Mutex<()>>,
    turn_limit: Mutex<Duration>,
}

struct Inner {
    db: DbHandle,
    root: PathBuf,
    fs: Arc<dyn FileSystem>,
    files: Arc<dyn FilePort>,
    notes_dir: PathBuf,
    clock: Arc<dyn holon_api::Clock>,
    bases: BaseSidecars,
    /// `None` while a save runs and after one that did not end well: then only
    /// the database knows.
    known: Mutex<Option<Known>>,
    hooks: Mutex<Hooks>,
    cost: Mutex<SaveCost>,
}

impl Drop for Inner {
    /// A quit waits for who drops it, and memory in the swap takes seconds.
    fn drop(&mut self) {
        let known = self
            .known
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        std::thread::spawn(move || drop(known));
    }
}

/// What the store knows the database and the bases hold.
#[derive(Default)]
struct Known {
    files: Files,
    /// Per owner of texts: the hashes of the copies on the disk.
    copies: BTreeMap<String, BTreeSet<String>>,
    /// The page of each file that a row gives one.
    pages: BTreeMap<FileKey, PageId>,
    hidden: BTreeMap<LineId, Hidden>,
    kept: BTreeMap<FileKey, KeptRow>,
}

/// The saved records; counts each one that is looked at.
#[derive(Default)]
struct Files {
    map: BTreeMap<FileKey, Saved>,
    touched: usize,
}

impl Files {
    fn get_mut(&mut self, key: &FileKey) -> Option<&mut Saved> {
        self.touched += 1;
        self.map.get_mut(key)
    }

    fn insert(&mut self, key: FileKey, saved: Saved) -> Option<Saved> {
        self.touched += 1;
        self.map.insert(key, saved)
    }

    fn remove(&mut self, key: &FileKey) -> Option<Saved> {
        self.touched += 1;
        self.map.remove(key)
    }
}

enum Saved {
    Record(Box<SyncRow>),
    /// The rows of this file cannot be read, or do not belong together. They
    /// stay until a whole record comes.
    NotKnown,
}

#[derive(Default)]
struct Hooks {
    stop: Option<usize>,
    pause: Option<Pause>,
}

/// The steps of one save or load.
struct Steps {
    count: usize,
    hooks: Hooks,
}

impl Steps {
    async fn next(&mut self, step: Step) -> Result<(), RecordError> {
        let this = self.count;
        self.count += 1;
        if self.hooks.stop == Some(this) {
            return Err(err(format!("stopped before {step:?}")));
        }
        if let Some(p) = self.hooks.pause.take_if(|p| p.before == this) {
            // A test that went away waits for nothing.
            let _ = p.reached.send(());
            let _ = p.go.await;
        }
        Ok(())
    }
}

/// The parts of a load that cannot be read.
#[derive(Default)]
struct Unread {
    /// A row does not say whose texts it names: then no text is swept.
    any: bool,
    told: Vec<Reason>,
    /// The owners whose texts stay.
    held: BTreeSet<String>,
    /// Table and rowid of each row that goes at the end of the load.
    gone: Vec<(&'static str, i64)>,
}

impl Unread {
    /// No record stands for the row: the user hears it one time.
    fn lost(&mut self, table: &'static str, row: &StorageEntity, what: String) {
        tracing::warn!("[RecordStore] {what}");
        self.any = true;
        if planted_faults::fault!(
            "holon-file-sync-ports::rec-damaged-row-is-silent",
            true,
            false
        ) {
            self.told.push(Reason(what));
        }
        if planted_faults::fault!("holon-file-sync-ports::rec-lost-row-stays", true, false) {
            self.goes(table, row);
        }
    }

    fn goes(&mut self, table: &'static str, row: &StorageEntity) {
        let Some(Value::Integer(n)) = row.get(ROW_NO) else {
            panic!("a row of {table} without a rowid: {row:?}");
        };
        self.gone.push((table, *n));
    }

    /// A record stands for the owner, and its texts stay.
    fn hold(&mut self, owner: String) {
        if planted_faults::fault!(
            "holon-file-sync-ports::rec-sweep-beside-a-base-not-known",
            true,
            false
        ) {
            self.held.insert(owner);
        }
    }
}

/// The name of the rowid in a row that [`Inner::rows`] gives.
const ROW_NO: &str = "row_no";

/// What the rows say about a file.
enum FileRows {
    Record(Box<SyncRow>),
    /// Only the `file` row counts.
    Older {
        row: OldRow,
        /// A `file_sync` record is there and does not belong to it.
        beside_record: bool,
    },
    /// With the read-only lines that the `file` row names.
    Unreadable {
        why: Bad,
        read_only: Result<Vec<EntityUri>, Bad>,
    },
}

/// The columns of a `file` row that a version without `file_sync` reads.
struct OldRow {
    read_only: Result<Vec<EntityUri>, Bad>,
    base_hash: Result<String, Bad>,
    refusal: Result<Option<String>, Bad>,
}

#[derive(Default)]
struct FilesRead {
    /// No two of them have the same page.
    files: Vec<(FileKey, PageId, FileRows)>,
    /// Each file that a row names, with a record or without one.
    named: Vec<FileKey>,
    /// Rows that say that the vault has files, also unreadable ones.
    rows: usize,
    /// Records whose `file` row is not there.
    alone: Vec<(FileKey, Box<SyncRow>)>,
}

type SlotRead = (StorageEntity, Result<(SlotName, SlotRowJ), Bad>);
type NoFileRead = (StorageEntity, Result<(PageId, NoFileJ), Bad>);

/// All that a load reads before it changes anything.
struct Tables {
    files: FilesRead,
    slots: Vec<SlotRead>,
    no_file: Vec<NoFileRead>,
    hidden: Vec<(StorageEntity, Result<Hidden, Bad>)>,
    kept: Vec<(StorageEntity, Result<KeptRow, Bad>)>,
    gone_together: Vec<(StorageEntity, Result<GoneTogether, Bad>)>,
    notes: Result<Vec<LineNote>, Bad>,
}

/// The row of `table`, for a save, which leaves out a damaged one and can
/// replace it before a load tells the user.
fn readable<T>(table: &str, key: &str, (row, read): (StorageEntity, Result<T, Bad>)) -> Option<T> {
    if read.is_err() {
        tracing::warn!(
            "[RecordStore] the row {:?} of {table} cannot be read, so this save leaves it out",
            row.get(key)
        );
    }
    // ALLOW(ok): the log has the row; the reason can hold a text of the user
    read.ok()
}

/// The rows of one file.
struct Claim {
    key: FileKey,
    /// The `file` row and the page in it.
    row: Option<StorageEntity>,
    page: Option<PageId>,
    sync: Option<(StorageEntity, Result<Box<SyncRow>, Bad>)>,
}

impl Claim {
    /// The `file` row, as it is or as the record would write it, has a base
    /// and no refusal: of two files with one page the home is such a file.
    fn has_base(&self) -> bool {
        match (&self.row, &self.sync) {
            (Some(row), _) => {
                let row = old_row(row);
                row.base_hash.is_ok_and(|h| !h.is_empty()) && matches!(row.refusal, Ok(None))
            }
            (None, Some((_, Ok(r)))) => !r.base.hash().is_empty(),
            (None, _) => false,
        }
    }
}

fn err(what: impl std::fmt::Display) -> RecordError {
    RecordError(Reason(what.to_string()))
}

fn file_uri(key: &FileKey) -> EntityUri {
    EntityUri::file(key.as_str())
}

/// The name and folder of a `file` row, as the sync of today writes them.
fn name_and_parent(key: &FileKey) -> (String, String) {
    match key.as_str().rsplit_once('/') {
        Some((folder, name)) => (name.to_string(), folder.to_string()),
        None => (key.as_str().to_string(), ".".to_string()),
    }
}

fn key_of_row(name: &str, parent: &str) -> Result<FileKey, Bad> {
    let path = if parent == "." {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    };
    parse_key(&path)
}

fn file_owner(key: &FileKey) -> String {
    key.as_str().to_string()
}

/// A slot or a page is never a file: a key has no empty part.
fn slot_owner(slot: &SlotName) -> String {
    format!("/slot/{}", slot.0)
}

fn no_file_owner(page: &PageId) -> String {
    format!("/no-file/{}", page.as_str())
}

/// The begin of the names of the copies of an owner.
fn owner_name(owner: &str) -> String {
    format!("{}-", BaseSidecars::hash(owner))
}

/// The name of the copy of a text in the bases: owner and hash. The sweep of a
/// version without `file_sync` removes names that end in `.intent`.
fn copy_name(owner: &str, hash: &str) -> String {
    planted_faults::fault!(
        "holon-file-sync-ports::rec-copy-has-an-old-name",
        format!("{}{hash}.text", owner_name(owner)),
        format!("{}.intent", BaseSidecars::hash(&format!("{owner}//{hash}")))
    )
}

fn is_copy_name(name: &str) -> bool {
    name.strip_suffix(".text").is_some_and(|stem| {
        stem.len() == 129
            && stem
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
    })
}

/// The folder of the bases, and the name of a base in it, as
/// [`BaseSidecars`] reads them.
const BASES: &str = "bases";

fn base_name(uri: &EntityUri) -> String {
    BaseSidecars::hash(&uri.to_string())
}

fn text_col(row: &StorageEntity, col: &str) -> Result<Option<String>, Bad> {
    match row.get(col) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(format!("column {col} is not text: {other:?}")),
    }
}

fn need_text(row: &StorageEntity, col: &str) -> Result<String, Bad> {
    text_col(row, col)?.ok_or_else(|| format!("column {col} is empty"))
}

fn tv(s: impl Into<String>) -> turso::Value {
    turso::Value::Text(s.into())
}

fn shown_j(s: &Shown) -> ShownJ {
    ShownJ {
        hash: BaseSidecars::hash(&s.text),
        stamp: (&s.stamp).into(),
    }
}

fn text_j(t: &str) -> TextJ {
    TextJ {
        hash: BaseSidecars::hash(t),
    }
}

/// What the places of a changed file hold after the save.
struct Place {
    base: Option<Arc<str>>,
    intent: Option<Arc<str>>,
    had_intent: bool,
    /// The record has no known base: an `.intent` of the rows before it stays.
    keep: bool,
}

type Places = BTreeMap<FileKey, Place>;

/// A later change of the same file replaces the texts; the first one knows
/// what the disk has.
fn place(
    places: &mut Places,
    key: &FileKey,
    before: Option<Saved>,
    base: Option<Arc<str>>,
    intent: Option<Arc<str>>,
    keep: bool,
) {
    // Without a record row the `.intent` of the version before can be there.
    let had_intent = match &before {
        Some(Saved::Record(row)) => row.open_write.is_some() || not_known_base(&row.base),
        Some(Saved::NotKnown) => true,
        None => !planted_faults::fault!("holon-file-sync-ports::old-intent-stays", false, true),
    };
    let keep = keep && before.is_some();
    let p = places.entry(key.clone()).or_insert(Place {
        base: None,
        intent: None,
        had_intent,
        keep,
    });
    p.base = base;
    p.intent = intent;
    p.keep = keep;
}

/// The texts of such an owner are not removed: a row before this one can name a
/// text that nobody has compared yet.
fn not_known_base(base: &BaseJ) -> bool {
    matches!(base, BaseJ::NotKnown(_))
        && !planted_faults::fault!(
            "holon-file-sync-ports::rec-save-without-a-base-drops-texts",
            false,
            true
        )
}

/// Notes the copies that `owner` keeps after the save.
fn keep_copies(
    kept: &mut BTreeMap<String, BTreeSet<String>>,
    owner: String,
    base: &BaseJ,
    copies: BTreeSet<String>,
) {
    if not_known_base(base) {
        kept.remove(&owner);
    } else {
        kept.insert(owner, copies);
    }
}

/// The texts of one save, by owner and hash.
#[derive(Default)]
struct Texts {
    copies: BTreeMap<(String, String), Arc<str>>,
}

impl Texts {
    fn add(&mut self, owner: &str, text: &Arc<str>) -> String {
        let hash = BaseSidecars::hash(text);
        self.copies
            .insert((owner.to_string(), hash.clone()), text.clone());
        hash
    }

    fn base_j(&mut self, owner: &str, base: &Base) -> BaseJ {
        match base {
            Base::Known { text, stamp } => BaseJ::Known {
                hash: self.add(owner, text),
                stamp: stamp.as_ref().map(StampJ::from),
            },
            Base::None => BaseJ::None,
            Base::NotKnown(r) => BaseJ::NotKnown(r.0.clone()),
        }
    }
}

fn change_j(change: &FileChange, texts: &mut Texts, owner: &str) -> ChangeJ {
    match change {
        FileChange::New { path, text } => {
            texts.add(owner, text);
            ChangeJ::New {
                path: path.as_str().to_string(),
                text: text_j(text),
            }
        }
        FileChange::Exchange { path, expect, text } => {
            texts.add(owner, &expect.text);
            texts.add(owner, text);
            ChangeJ::Exchange {
                path: path.as_str().to_string(),
                expect: shown_j(expect),
                text: text_j(text),
            }
        }
        FileChange::Remove { path, expect } => {
            texts.add(owner, &expect.text);
            ChangeJ::Remove {
                path: path.as_str().to_string(),
                expect: shown_j(expect),
            }
        }
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    }
}

fn new_text(change: &FileChange) -> Option<&Arc<str>> {
    match change {
        FileChange::New { text, .. } | FileChange::Exchange { text, .. } => Some(text),
        FileChange::Remove { .. } => None,
        FileChange::Move { .. } => unreachable!("a move opens no write"),
    }
}

fn sync_row(r: &FileRecord, texts: &mut Texts) -> SyncRow {
    let FileRecord {
        file,
        page,
        base,
        base_young,
        base_file,
        folder,
        store,
        stored,
        paired,
        format,
        saved,
        over,
        being_taken_in,
        old_title,
        open_write,
        lines,
        new_ids,
        refusal,
        home_unread,
        waits,
        owes,
    } = r;
    let owner = file_owner(file);
    let base = texts.base_j(&owner, base);
    let open_write = open_write.as_ref().map(
        |OpenWrite {
             change,
             lines,
             slot,
         }| OpenWriteJ {
            change: change_j(change, texts, &owner),
            lines: lines.clone(),
            slot: slot.0.clone(),
        },
    );
    SyncRow {
        file: file.as_str().to_string(),
        page: page.clone(),
        store: store.as_ref().map(|v| v.0.clone()),
        stored: planted_faults::fault!(
            "holon-file-sync-ports::rec-stored-not-saved",
            stored.as_ref().map(hash_hex),
            None
        ),
        paired: planted_faults::fault!(
            "holon-file-sync-ports::rec-paired-not-saved",
            *paired,
            false
        ),
        format: format.as_ref().map(|v| v.0.clone()),
        saved: planted_faults::fault!(
            "holon-file-sync-ports::rec-saved-stamp-not-saved",
            saved.as_ref().map(StampJ::from),
            None
        ),
        over: planted_faults::fault!(
            "holon-file-sync-ports::rec-over-not-saved",
            over.iter()
                .map(|(line, at)| (line.clone(), at.to_string()))
                .collect(),
            BTreeMap::new()
        ),
        being_taken_in: *being_taken_in,
        old_title: planted_faults::fault!(
            "holon-file-sync-ports::rec-old-title-not-saved",
            old_title.clone(),
            None
        ),
        base,
        base_young: planted_faults::fault!(
            "holon-file-sync-ports::rec-young-base-is-saved-as-sure",
            *base_young,
            false
        ),
        folder: planted_faults::fault!(
            "holon-file-sync-ports::rec-folder-not-saved",
            folder.clone(),
            None
        ),
        base_file: planted_faults::fault!(
            "holon-file-sync-ports::rec-base-file-not-saved",
            base_file.as_ref().map(|file| file.as_str().to_string()),
            None
        ),
        open_write: planted_faults::fault!(
            "holon-file-sync-ports::base-saved-without-open-write",
            open_write,
            None
        ),
        lines: marks_j(lines),
        new_ids: new_ids.iter().map(NewIdJ::from).collect(),
        refusal: refusal.as_ref().map(RefusalJ::from),
        home_unread: planted_faults::fault!(
            "holon-file-sync-ports::rec-home-unread-not-saved",
            *home_unread,
            false
        ),
        waits: waits.iter().map(WaitJ::from).collect(),
        owes: owes.iter().map(OwedJ::from).collect(),
    }
}

/// [`FileRecord::learn`] on a saved row. Only whether its base is the text of
/// the sender counts, so no text is read.
fn learn(row: &mut SyncRow, other: &OtherMarks) -> Result<(), RecordError> {
    let mut record = not_known(&other.file, &row.page, Reason(String::new()));
    if let Some(text) = &other.first_at
        && planted_faults::fault!(
            "holon-file-sync-ports::rec-first-mark-is-dropped",
            row.base.hash() == BaseSidecars::hash(text),
            false
        )
    {
        record.base = Base::Known {
            text: text.clone(),
            stamp: None,
        };
    }
    record.lines = parse_marks(&row.lines).map_err(err)?;
    record.learn(other);
    row.lines = marks_j(&record.lines);
    Ok(())
}

/// The copy of the record in the `file` table.
fn upsert_file(key: &FileKey, row: &SyncRow) -> Result<(String, Vec<turso::Value>), RecordError> {
    let id = file_uri(key);
    let (name, parent) = name_and_parent(key);
    let document = File::document_id_text(&row.page).map_err(err)?;
    let read_only = row.read_only();
    let members = if read_only.is_empty() {
        turso::Value::Null
    } else {
        let ids: Vec<&str> = read_only.iter().map(|b| b.as_str()).collect();
        tv(serde_json::to_string(&ids).map_err(err)?)
    };
    // The columns of the version before that `file_sync` holds now.
    let old_columns = planted_faults::fault!(
        "holon-file-sync-ports::rec-upsert-keeps-old-columns",
        ", ingest_refusal = NULL, exchange_inode = NULL",
        ""
    );
    Ok((
        format!(
            "INSERT INTO file (id, name, parent_id, document_id, read_only_blocks, base_hash) \
                 VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET \
                 name = excluded.name, parent_id = excluded.parent_id, \
                 document_id = excluded.document_id, \
                 read_only_blocks = excluded.read_only_blocks, \
                 base_hash = excluded.base_hash{old_columns}"
        ),
        vec![
            tv(id.as_str()),
            tv(name),
            tv(parent),
            tv(document),
            members,
            tv(row.base.hash()),
        ],
    ))
}

fn upsert_sync(key: &FileKey, row: &SyncRow) -> Result<(String, Vec<turso::Value>), RecordError> {
    Ok((
        "INSERT INTO file_sync (id, record) VALUES (?, ?) \
         ON CONFLICT(id) DO UPDATE SET record = excluded.record"
            .to_string(),
        vec![
            tv(file_uri(key).as_str()),
            tv(to_json(&SyncJ::Record(Box::new(row.clone()))).map_err(err)?),
        ],
    ))
}

/// The mark of a file without a record. A row that is there says more than a
/// mark, also when it cannot be read.
fn insert_mark(key: &FileKey) -> Result<(String, Vec<turso::Value>), RecordError> {
    let there = planted_faults::fault!(
        "holon-file-sync-ports::rec-mark-makes-a-damaged-base-known",
        "NOTHING",
        "UPDATE SET record = excluded.record"
    );
    Ok((
        format!("INSERT INTO file_sync (id, record) VALUES (?, ?) ON CONFLICT(id) DO {there}"),
        vec![
            tv(file_uri(key).as_str()),
            tv(to_json(&SyncJ::Mark).map_err(err)?),
        ],
    ))
}

/// The create event of a page that a file brought in, as the sync of today
/// writes it; one for each page.
fn history_statement(
    page: &PageId,
    at_millis: i64,
) -> Result<(String, Vec<turso::Value>), RecordError> {
    let event = holon_api::HistoryEvent::create_event(
        "block",
        page.as_str(),
        &holon_api::OpOrigin::Ingest,
        at_millis,
    );
    let opt = |o: Option<String>| o.map_or(turso::Value::Null, turso::Value::Text);
    let once = planted_faults::fault!(
        "holon-file-sync-ports::history-twice",
        "AND op_name = 'create'",
        "AND 0"
    );
    Ok((
        format!(
            "INSERT INTO block_history (entity_name, block_id, op_name, origin, transition_id, \
             session_id, tool_call_id, effect_id, field, old_value, new_value, at_millis, day, \
             op_group) SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             (SELECT COALESCE(MAX(op_group), 0) + 1 FROM block_history) \
             WHERE NOT EXISTS (SELECT 1 FROM block_history WHERE block_id = ? {once})"
        ),
        vec![
            tv(event.entity_name),
            tv(event.block_id.clone()),
            tv(event.op_name),
            tv(event.origin),
            opt(event.transition_id),
            opt(event.session_id),
            opt(event.tool_call_id),
            opt(event.effect_id),
            opt(event.field),
            opt(event.old_value),
            opt(event.new_value),
            turso::Value::Integer(event.at_millis),
            tv(holon_api::history::utc_day(event.at_millis)),
            tv(event.block_id),
        ],
    ))
}

impl RecordStore {
    /// Makes the tables of the records; the `file` table must be there.
    pub async fn open(
        db: DbHandle,
        vault_root: &Path,
        fs: Arc<dyn FileSystem>,
        files: Arc<dyn FilePort>,
        clock: Arc<dyn holon_api::Clock>,
    ) -> Result<Self, RecordError> {
        for ddl in RECORD_TABLES {
            db.execute_ddl(ddl).await.map_err(err)?;
        }
        Ok(Self {
            inner: Arc::new(Inner {
                db,
                root: vault_root.to_path_buf(),
                notes_dir: undone_deletions_file::in_org_folder(vault_root),
                clock,
                bases: BaseSidecars::new(vault_root, fs.clone()),
                fs,
                files,
                known: Mutex::new(None),
                hooks: Mutex::new(Hooks::default()),
                cost: Mutex::new(SaveCost::default()),
            }),
            turn: Arc::default(),
            turn_limit: Mutex::new(TURN_LIMIT),
        })
    }

    /// Each version of the store that a record names. None when a row is
    /// damaged: it can have named a newer one. None either while a file is not
    /// read since a join, because the store can lack what only that file has.
    pub async fn store_versions(&self) -> Result<HashSet<StoreVersion>, RecordError> {
        let mut unread = Unread::default();
        let read = self.inner.read_files(&mut unread).await?;
        let mut versions = HashSet::new();
        for (_, _, said) in read.files {
            match said {
                FileRows::Record(row) => versions.extend(row.store.map(StoreVersion)),
                FileRows::Older { .. } => {}
                FileRows::Unreadable { .. } => unread.any = true,
            }
        }
        let joined = planted_faults::fault!(
            "holon-file-sync-ports::rec-a-joined-store-has-all-that-the-files-have",
            !self.inner.rows("file_joined", &["one"]).await?.is_empty(),
            false
        );
        if unread.any || joined {
            versions.clear();
        }
        Ok(versions)
    }

    /// The store of now came from a join, so no record says anything about it.
    /// Before the load of a start: no sync runs. A second call of the same join
    /// is harmless.
    pub async fn joined(&self) -> Result<(), RecordError> {
        self.in_turn(|store| async move { store.forget_the_records().await })
            .await
    }

    /// For tests: how long a load or a save waits for its turn.
    pub fn wait_for_a_turn(&self, limit: Option<Duration>) {
        *self.turn_limit.lock().expect("limit lock") = limit.unwrap_or(TURN_LIMIT);
    }

    /// For tests: the save or load that takes the next turn stops before its
    /// step `n` (counted from 0 over [`Step`]s), as the end of the process
    /// would stop it.
    pub fn stop_before_step(&self, n: Option<usize>) {
        self.inner.hooks.lock().expect("hooks lock").stop = n;
    }

    pub fn pause_before_step(&self, pause: Pause) {
        self.inner.hooks.lock().expect("hooks lock").pause = Some(pause);
    }

    pub fn cost_of_last_save(&self) -> SaveCost {
        *self.inner.cost.lock().expect("cost lock")
    }

    /// Runs `work` as a task that holds the turn: a dropped caller stops
    /// neither the work nor a write that it began.
    async fn in_turn<T, W>(&self, work: impl FnOnce(Arc<Inner>) -> W) -> Result<T, RecordError>
    where
        T: Send + 'static,
        W: Future<Output = Result<T, RecordError>> + Send + 'static,
    {
        let turn = planted_faults::fault!(
            "holon-file-sync-ports::rec-saves-side-by-side",
            self.turn.clone(),
            Arc::default()
        );
        let limit = planted_faults::fault!(
            "holon-file-sync-ports::rec-a-hanging-save-holds-all",
            *self.turn_limit.lock().expect("limit lock"),
            Duration::from_secs(3600)
        );
        // ALLOW(physical_time): a hang guard; a test clock may stand still.
        // Without `unconstrained` a first poll late in a long poll of the
        // caller can miss its place in the queue.
        let turn = tokio::task::unconstrained(tokio::time::timeout(limit, turn.lock_owned()))
            .await
            .map_err(|_| {
                err(format!(
                    "a load or a save before this one did not end in {limit:?}; nothing was done"
                ))
            })?;
        let work = work(self.inner.clone());
        if planted_faults::fault!(
            "holon-file-sync-ports::rec-dropped-save-ends-in-the-middle",
            false,
            true
        ) {
            return work.await;
        }
        let task = tokio::spawn(async move {
            let done = work.await;
            // The caller can be gone.
            if let Err(e) = &done {
                tracing::warn!("[RecordStore] {e}");
            }
            drop(turn);
            done
        });
        match task.await {
            Ok(done) => done,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => Err(err(format!("the runtime ended: {e}"))),
        }
    }
}

#[async_trait]
impl RecordPort for RecordStore {
    async fn load(&self) -> Result<Loaded, RecordError> {
        self.in_turn(|store| {
            let hooks = std::mem::take(&mut *store.hooks.lock().expect("hooks lock"));
            async move { store.load_records(hooks).await }
        })
        .await
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
        let changes = changes.to_vec();
        self.in_turn(|store| {
            let hooks = std::mem::take(&mut *store.hooks.lock().expect("hooks lock"));
            async move { store.save_changes(&changes, hooks).await }
        })
        .await
    }
}

impl Inner {
    /// All rows of a table. The database gives no row at all when one has a
    /// blob, so a blob comes as a number, which no column of these tables
    /// holds.
    async fn rows(&self, table: &str, cols: &[&str]) -> Result<Vec<StorageEntity>, RecordError> {
        let cols: Vec<String> = cols
            .iter()
            .map(|c| format!("CASE typeof({c}) WHEN 'blob' THEN 0 ELSE {c} END AS {c}"))
            .collect();
        let sql = format!("SELECT rowid AS {ROW_NO}, {} FROM {table}", cols.join(", "));
        self.db
            .query_positional(&sql, Vec::new())
            .await
            .map_err(|e| err(format!("{sql}: {e}")))
    }

    fn bases_dir(&self) -> std::io::Result<Option<StateDir>> {
        StateDir::find(self.fs.as_ref(), &self.root, Path::new(BASES))
    }

    async fn copy(&self, owner: &str, hash: &str) -> std::io::Result<Option<String>> {
        match self.bases_dir()? {
            Some(dir) => {
                let path = dir.path().join(copy_name(owner, hash));
                self.fs.read_own_file(&path).await
            }
            None => Ok(None),
        }
    }

    async fn drop_copy(&self, owner: &str, hash: &str) -> std::io::Result<()> {
        match self.bases_dir()? {
            Some(dir) => {
                let path = dir.path().join(copy_name(owner, hash));
                gone_is_fine(self.fs.remove(&path).await)
            }
            None => Ok(()),
        }
    }

    async fn write_copy(&self, owner: &str, hash: &str, text: &str) -> std::io::Result<()> {
        let path = self.bases_for_save()?.join(copy_name(owner, hash));
        self.fs.write(&path, text.as_bytes()).await
    }

    /// Removes the bases, open writes and copies that no row names. One that
    /// cannot be removed is told, and stays for a later load.
    async fn sweep(
        &self,
        live: &[EntityUri],
        copies: &BTreeMap<String, BTreeSet<String>>,
        held: &BTreeSet<String>,
    ) -> Result<(), RecordError> {
        let stops = |e: &std::io::Error| {
            is_not_real(e)
                || planted_faults::fault!(
                    "holon-file-sync-ports::rec-sweep-error-stops-the-load",
                    false,
                    true
                )
        };
        match self.bases.sweep(live).await {
            Err(e) if stops(&e) => return Err(err(format!("the sweep of the bases: {e}"))),
            Err(e) => tracing::warn!("[RecordStore] the sweep of the bases: {e}"),
            Ok(_) => {}
        }
        let named: BTreeSet<String> = copies
            .iter()
            .flat_map(|(owner, hashes)| hashes.iter().map(|h| copy_name(owner, h)))
            .collect();
        let held: BTreeSet<String> = held.iter().map(|o| owner_name(o)).collect();
        let dir = self
            .bases_dir()
            .map_err(|e| err(format!("the sweep of the copies: {e}")))?;
        let Some(dir) = dir else { return Ok(()) };
        let files = match self.fs.list_dir(dir.path()) {
            Ok(files) => files,
            Err(e) => {
                tracing::warn!("[RecordStore] the sweep of the copies: {e}");
                return Ok(());
            }
        };
        for path in files {
            let of_no_row = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| is_copy_name(n) && !named.contains(n) && !held.contains(&n[..65]));
            if !of_no_row {
                continue;
            }
            match gone_is_fine(self.fs.remove(&path).await) {
                Err(e) if stops(&e) => return Err(err(format!("the sweep of the copies: {e}"))),
                Err(e) => tracing::warn!("[RecordStore] the sweep of the copies: {e}"),
                Ok(()) => {}
            }
        }
        Ok(())
    }

    /// The text that `hash` names for `owner`: its copy, or for a file the
    /// base or the open write of the version before.
    async fn text(
        &self,
        owner: &str,
        file: Option<&EntityUri>,
        hash: &str,
    ) -> Result<Arc<str>, Bad> {
        let found = self
            .copy(owner, hash)
            .await
            .map_err(|e| format!("copy of text {hash}: {e}"))?;
        let accept = |text: &String| {
            planted_faults::fault!(
                "holon-file-sync-ports::text-without-hash-check",
                BaseSidecars::hash(text) == hash,
                true
            )
        };
        if let Some(text) = found.filter(accept) {
            return Ok(text.into());
        }
        if let Some(file) = file {
            if let Some(text) = self
                .bases
                .get(file, hash)
                .await
                .map_err(|e| format!("base {hash}: {e}"))?
            {
                return Ok(text.into());
            }
            let intent = self
                .bases
                .intents(std::slice::from_ref(file))
                .await
                .map_err(|e| format!("intent {hash}: {e}"))?;
            if let Some((_, text)) = intent.into_iter().find(|(_, t)| accept(t)) {
                return Ok(text.into());
            }
        }
        Err(format!("no text with hash {hash} for {owner}"))
    }

    async fn shown(&self, owner: &str, file: Option<&EntityUri>, s: &ShownJ) -> Result<Shown, Bad> {
        Ok(Shown {
            text: self.text(owner, file, &s.hash).await?,
            stamp: s.stamp.parse()?,
            // The row does not say it.
            young: true,
        })
    }

    async fn base(&self, owner: &str, file: Option<&EntityUri>, b: &BaseJ) -> Result<Base, Bad> {
        Ok(match b {
            BaseJ::Known { hash, stamp } => {
                let stamp = stamp.as_ref().map(StampJ::parse).transpose()?;
                match self.text(owner, file, hash).await {
                    Ok(text) => Base::Known { text, stamp },
                    Err(_)
                        if planted_faults::fault!(
                            "holon-file-sync-ports::missing-base-reads-as-none",
                            false,
                            true
                        ) =>
                    {
                        Base::None
                    }
                    Err(why) => Base::NotKnown(Reason(why)),
                }
            }
            BaseJ::None => Base::None,
            BaseJ::NotKnown(r) => Base::NotKnown(Reason(r.clone())),
        })
    }

    async fn change(&self, owner: &str, file: &EntityUri, c: &ChangeJ) -> Result<FileChange, Bad> {
        Ok(match c {
            ChangeJ::New { path, text } => FileChange::New {
                path: parse_key(path)?,
                text: self.text(owner, Some(file), &text.hash).await?,
            },
            ChangeJ::Exchange { path, expect, text } => FileChange::Exchange {
                path: parse_key(path)?,
                expect: self.shown(owner, Some(file), expect).await?,
                text: self.text(owner, Some(file), &text.hash).await?,
            },
            ChangeJ::Remove { path, expect } => FileChange::Remove {
                path: parse_key(path)?,
                expect: self.shown(owner, Some(file), expect).await?,
            },
        })
    }
    /// The record of a file whose `file_sync` row is there and readable.
    async fn record(&self, key: &FileKey, row: &SyncRow) -> Result<FileRecord, Bad> {
        let SyncRow {
            file: _, // `key`
            page,
            store,
            stored,
            paired,
            format,
            saved,
            over,
            being_taken_in,
            old_title,
            base,
            base_young,
            base_file,
            folder,
            open_write,
            lines,
            new_ids,
            refusal,
            home_unread,
            waits,
            owes,
        } = row;
        let owner = file_owner(key);
        let uri = file_uri(key);
        let mut base = self.base(&owner, Some(&uri), base).await?;
        let mut being_taken_in = *being_taken_in;
        let open_write = match open_write {
            None => None,
            Some(w) => match self.change(&owner, &uri, &w.change).await {
                Ok(change) => Some(OpenWrite {
                    change,
                    lines: w.lines.clone(),
                    slot: parse_slot(&w.slot)?,
                }),
                // Without its texts the write cannot be compared: the file is
                // taken in again, and no line of it counts as deleted.
                Err(why) => {
                    base = Base::NotKnown(Reason(format!("the open write: {why}")));
                    being_taken_in = Some(TakenText::NotKnown);
                    None
                }
            },
        };
        let over = over.iter().map(|(line, at)| {
            let at = at
                .parse()
                .map_err(|e| format!("the time {at:?} of {line}: {e}"))?;
            Ok((line.clone(), at))
        });
        Ok(FileRecord {
            file: key.clone(),
            page: page.clone(),
            base,
            store: store.clone().map(StoreVersion),
            stored: stored.as_deref().map(parse_hash).transpose()?,
            base_young: *base_young,
            base_file: base_file.as_deref().map(parse_key).transpose()?,
            folder: folder.clone(),
            paired: *paired,
            format: format.clone().map(FormatVersion),
            saved: saved.as_ref().map(StampJ::parse).transpose()?,
            over: over.collect::<Result<_, Bad>>()?,
            being_taken_in,
            old_title: old_title.clone(),
            open_write,
            lines: parse_marks(lines)?,
            new_ids: new_ids
                .iter()
                .map(NewIdJ::parse)
                .collect::<Result<_, _>>()?,
            refusal: refusal.as_ref().map(RefusalJ::parse).transpose()?,
            home_unread: *home_unread,
            waits: waits.iter().map(WaitJ::parse).collect::<Result<_, _>>()?,
            owes: owes.iter().map(|o| Owed::from(*o)).collect(),
        })
    }

    async fn slot(&self, name: SlotName, j: SlotRowJ) -> Result<(SlotRow, BTreeSet<String>), Bad> {
        let SlotRowJ {
            page,
            file,
            old,
            decided,
            came_off,
            changed,
            back,
            pasted,
            copies,
            holds,
            read,
            store,
            new_ids,
            was_page_for_ns,
        } = j;
        let slot = SlotRow {
            old: self.base(&slot_owner(&name), None, &old).await?,
            page,
            file: parse_key(&file)?,
            decided: (decided.0.parse()?, parse_hash(&decided.1)?),
            came_off: WallTime(came_off),
            changed: changed.map(WallTime),
            back,
            pasted,
            copies,
            holds: holds.into(),
            read: read
                .map(|(stamp, hash)| Ok::<_, Bad>((stamp.parse()?, parse_hash(&hash)?)))
                .transpose()?,
            store: store.map(StoreVersion),
            new_ids: new_ids
                .iter()
                .map(NewIdJ::parse)
                .collect::<Result<_, _>>()?,
            was_page_for: parse_dur(was_page_for_ns)?,
            name,
        };
        Ok((slot, base_hashes(&old)))
    }

    async fn no_file(&self, page: PageId, j: NoFileJ) -> Result<(NoFile, BTreeSet<String>), Bad> {
        let NoFileJ {
            why,
            base,
            base_file,
            lines,
            store,
            state,
        } = j;
        let no_file = NoFile {
            base: self.base(&no_file_owner(&page), None, &base).await?,
            base_file: parse_key(&base_file)?,
            lines: parse_marks(&lines)?,
            store: store.map(StoreVersion),
            state: state.as_deref().map(parse_hash).transpose()?,
            why: match why {
                WhyNoFileJ::GoneWithNews => WhyNoFile::GoneWithNews,
                WhyNoFileJ::Replaced { by, at } => WhyNoFile::Replaced {
                    by,
                    at: parse_key(&at)?,
                },
                WhyNoFileJ::Going { at } => WhyNoFile::Going {
                    at: parse_key(&at)?,
                },
            },
            page,
        };
        Ok((no_file, base_hashes(&base)))
    }

    /// The folder of the bases for a write of a save, which never makes the
    /// mark of the vault.
    fn bases_for_save(&self) -> std::io::Result<PathBuf> {
        let fs = self.fs.as_ref();
        if planted_faults::fault!(
            "holon-file-sync-ports::rec-save-makes-the-vault-mark",
            false,
            true
        ) {
            return Ok(StateDir::ensure(fs, &self.root, Path::new(BASES))?
                .path()
                .to_path_buf());
        }
        let missing = |what: &str| {
            std::io::Error::new(
                ErrorKind::NotFound,
                format!("{what} is not in the vault folder {}", self.root.display()),
            )
        };
        let mark = StateDir::find(fs, &self.root, Path::new(""))?
            .ok_or_else(|| missing(&format!("{VAULT_STATE_DIR}/")))?;
        if let Some(dir) = StateDir::find(fs, &self.root, Path::new(BASES))? {
            return Ok(dir.path().to_path_buf());
        }
        match self.fs.create_dir(&mark.path().join(BASES)) {
            Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        StateDir::find(fs, &self.root, Path::new(BASES))?
            .map(|dir| dir.path().to_path_buf())
            .ok_or_else(|| missing(&format!("{VAULT_STATE_DIR}/{BASES}/")))
    }

    async fn write_base(&self, uri: &EntityUri, text: &str) -> std::io::Result<()> {
        let path = self.bases_for_save()?.join(base_name(uri));
        self.fs.write(&path, text.as_bytes()).await
    }

    async fn write_intent(&self, uri: &EntityUri, text: &str) -> std::io::Result<()> {
        let name = format!("{}.intent", base_name(uri));
        self.fs
            .write(&self.bases_for_save()?.join(name), text.as_bytes())
            .await
    }

    fn vault_marked(&self) -> Result<bool, RecordError> {
        Ok(StateDir::find(self.fs.as_ref(), &self.root, Path::new(""))
            .map_err(|e| {
                err(format!(
                    "look at {VAULT_STATE_DIR}/ in {}: {e}",
                    self.root.display()
                ))
            })?
            .is_some())
    }

    /// A save writes nothing into a vault folder without its mark.
    fn need_the_mark(&self) -> Result<(), RecordError> {
        if self.vault_marked()?
            || planted_faults::fault!(
                "holon-file-sync-ports::save-without-the-vault-mark",
                false,
                true
            )
        {
            return Ok(());
        }
        Err(err(format!(
            "{VAULT_STATE_DIR}/ is not in the vault folder {}: nothing is saved; the next load \
             makes it again when the files of the vault are there",
            self.root.display()
        )))
    }

    /// Makes `.holon/` when no row names a file, or when a file that a row
    /// names is there. Else the drive of the vault is not there.
    fn mark_the_vault(&self, files: &FilesRead) -> Result<(), RecordError> {
        if self.vault_marked()? {
            return Ok(());
        }
        let mut a_file_is_there = false;
        for key in &files.named {
            let path = self.root.join(key.as_str());
            if self
                .fs
                .entry_at(&path)
                .map_err(|e| err(format!("look at {}: {e}", path.display())))?
                .is_some()
            {
                a_file_is_there = true;
                break;
            }
        }
        let make = planted_faults::fault!(
            "holon-file-sync-ports::load-always-makes-the-vault-mark",
            files.rows == 0 || a_file_is_there,
            true
        );
        if !make {
            return Err(err(format!(
                "the vault folder {} is not there: {} rows name files, none of these files is \
                 there, and {VAULT_STATE_DIR}/ is missing",
                self.root.display(),
                files.rows
            )));
        }
        StateDir::ensure(self.fs.as_ref(), &self.root, Path::new("")).map_err(|e| {
            err(format!(
                "make {VAULT_STATE_DIR}/ in {}: {e}",
                self.root.display()
            ))
        })?;
        Ok(())
    }

    fn notes_path(&self) -> PathBuf {
        undone_deletions_file::path(&self.notes_dir)
    }

    /// The saved notes, or why the file cannot be parsed. A file that the disk
    /// does not give, or that a newer Holon wrote, is an error.
    async fn read_notes(&self) -> Result<Result<Vec<LineNote>, Bad>, RecordError> {
        let path = self.notes_path();
        match self
            .fs
            .entry_at(&path)
            .map_err(|e| err(format!("look at the notes at {}: {e}", path.display())))?
        {
            None => {
                let placeholder =
                    path.with_file_name(format!(".{}.icloud", undone_deletions_file::FILE_NAME));
                let elsewhere = self
                    .fs
                    .entry_at(&placeholder)
                    .map_err(|e| err(format!("look at {}: {e}", placeholder.display())))?
                    .is_some();
                if elsewhere
                    && planted_faults::fault!(
                        "holon-file-sync-ports::rec-notes-not-here-read-as-none",
                        true,
                        false
                    )
                {
                    return Err(err(format!(
                        "the notes at {} are not on this disk yet: only their placeholder is there",
                        path.display()
                    )));
                }
                return Ok(Ok(Vec::new()));
            }
            Some(EntryKind::File) => {}
            Some(other) => {
                return Err(err(format!(
                    "the notes at {} are {other:?}, not a file",
                    path.display()
                )));
            }
        }
        let bytes = self
            .fs
            .read(&path)
            .await
            .map_err(|e| err(format!("read the notes at {}: {e}", path.display())))?;
        parse_notes(&bytes).map_err(|e| err(format!("the notes at {}: {e}", path.display())))
    }

    /// Moves notes that cannot be parsed aside, and says so.
    async fn move_notes_aside(&self, why: Bad) -> Result<Reason, RecordError> {
        if planted_faults::fault!(
            "holon-file-sync-ports::damaged-notes-stop-the-load",
            false,
            true
        ) {
            return Err(err(why));
        }
        let path = self.notes_path();
        let aside = self.free_aside_name(&path)?;
        self.fs.rename(&path, &aside).await.map_err(|e| {
            err(format!(
                "move the damaged notes {} to {}: {e}",
                path.display(),
                aside.display()
            ))
        })?;
        Ok(Reason(format!(
            "the notes at {} cannot be read ({why}); they are moved to {}",
            path.display(),
            aside.display()
        )))
    }

    fn free_aside_name(&self, path: &Path) -> Result<PathBuf, RecordError> {
        let mut n = 0u32;
        loop {
            let aside =
                path.with_file_name(format!("{}.damaged.{n}", undone_deletions_file::FILE_NAME));
            let taken = self
                .fs
                .entry_at(&aside)
                .map_err(|e| err(format!("look at {}: {e}", aside.display())))?;
            if taken.is_none() {
                return Ok(aside);
            }
            n += 1;
        }
    }

    async fn write_notes<'a>(
        &self,
        notes: impl Iterator<Item = &'a LineNote>,
    ) -> Result<(), RecordError> {
        let entries: Vec<LineNoteJ> = notes.map(LineNoteJ::from).collect();
        let text = to_json(&entries).map_err(err)?;
        let path = self.notes_path();
        self.need_the_mark()?;
        self.fs
            .create_dir_all(&self.notes_dir)
            .await
            .map_err(|e| err(format!("make {}: {e}", self.notes_dir.display())))?;
        // They are nowhere else, so they must survive a power cut.
        let to = path.clone();
        tokio::task::spawn_blocking(move || write_durable_blocking(&to, text.as_bytes()))
            .await
            .map_err(err)?
            .map_err(|e| err(format!("write the notes to {}: {e}", path.display())))
    }

    /// Files in `.holon/slots/` and in each `.holon-slots/` below the vault,
    /// and exchange files of the version before beside their pages, that
    /// `named` does not hold. A file at the second name of a slot, where a
    /// removal left it, counts as this slot. Dot folders and links are not
    /// entered; a `try.` file is a probe of the disk port, never a text of the
    /// user. A folder below the vault that cannot be listed or entered is left
    /// out with a warning: its slots come at a load after it can be read again.
    /// A file whose name is no text is told in `told`.
    fn lost_slots(
        &self,
        named: &BTreeSet<String>,
        told: &mut Vec<Reason>,
    ) -> Result<Vec<SlotName>, RecordError> {
        // The entries of a folder, and what each of them is.
        let entries = |dir: &Path| {
            let found = self.fs.list_dir(dir).and_then(|paths| {
                let look = |path: PathBuf| match self.fs.entry_at(&path) {
                    Err(e)
                        if planted_faults::fault!(
                            "holon-file-sync-ports::rec-folder-not-entered-stops-the-load",
                            false,
                            true
                        ) =>
                    {
                        Err(std::io::Error::other(e))
                    }
                    kind => Ok((kind?, path)),
                };
                paths.into_iter().map(look).collect::<Result<Vec<_>, _>>()
            });
            let below = dir != self.root && !dir.starts_with(self.root.join(VAULT_STATE_DIR));
            match found {
                Err(e)
                    if below
                        && e.kind() == ErrorKind::PermissionDenied
                        && !planted_faults::fault!(
                            "holon-file-sync-ports::unreadable-folder-stops-the-load",
                            false,
                            true
                        ) =>
                {
                    tracing::warn!(
                        "[RecordStore] the folder {} cannot be read, its lost slots are not looked for: {e}",
                        dir.display()
                    );
                    Ok(Vec::new())
                }
                // It went during the walk, or a file took its name.
                Err(e)
                    if below
                        && matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                        && !planted_faults::fault!(
                            "holon-file-sync-ports::rec-gone-folder-stops-the-load",
                            false,
                            true
                        ) =>
                {
                    Ok(Vec::new())
                }
                found => found.map_err(|e| err(format!("read the folder {}: {e}", dir.display()))),
            }
        };
        let links = planted_faults::fault!(
            "holon-file-sync-ports::lost-slots-follow-links",
            false,
            true
        );
        let slot_of = |path: PathBuf| {
            let going = planted_faults::fault!(
                "holon-file-sync-ports::rec-second-name-is-a-slot",
                path.extension().is_some_and(|e| e == GOING),
                false
            );
            if going { path.with_extension("") } else { path }
        };
        let mut slot_folders = Vec::new();
        let in_state = self.root.join(VAULT_STATE_DIR).join("slots");
        if StateDir::find(self.fs.as_ref(), &self.root, Path::new("slots"))
            .map_err(|e| err(format!("look at {}: {e}", in_state.display())))?
            .is_some()
        {
            slot_folders.push(in_state);
        }
        let mut slots = Vec::new();
        let mut folders = vec![self.root.clone()];
        while let Some(dir) = folders.pop() {
            for (found, path) in entries(&dir)? {
                let slot = slot_of(path.clone());
                if found == Some(EntryKind::File)
                    && atomic_temp_target(&slot).is_some()
                    && planted_faults::fault!(
                        "holon-file-sync-ports::rec-old-exchange-file-is-not-found",
                        true,
                        false
                    )
                {
                    slots.push(slot);
                    continue;
                }
                if found != Some(EntryKind::Folder) && !(links && found == Some(EntryKind::Link)) {
                    continue;
                }
                let name = path.file_name().and_then(|n| n.to_str());
                match name {
                    Some(OTHER_DISK_SLOTS) => slot_folders.push(path),
                    Some(n)
                        if n.starts_with('.')
                            && !planted_faults::fault!(
                                "holon-file-sync-ports::lost-slots-enter-dot-folders",
                                false,
                                true
                            ) => {}
                    _ => folders.push(path),
                }
            }
        }
        for dir in slot_folders {
            for (found, path) in entries(&dir)? {
                if found != Some(EntryKind::File) && !(links && found == Some(EntryKind::Link)) {
                    continue;
                }
                let is_probe = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("try."))
                    && !planted_faults::fault!(
                        "holon-file-sync-ports::lost-slots-count-probes",
                        false,
                        true
                    );
                if !is_probe {
                    slots.push(slot_of(path));
                }
            }
        }
        let mut lost = Vec::new();
        for path in slots {
            let rel = path
                .strip_prefix(&self.root)
                .expect("the walk stays below the vault")
                .to_str();
            let Some(rel) = rel else {
                let what = format!("the slot {} has a name that is no text", path.display());
                if planted_faults::fault!(
                    "holon-file-sync-ports::rec-name-that-is-no-text-stops-the-load",
                    false,
                    true
                ) {
                    return Err(err(what));
                }
                told.push(Reason(what));
                continue;
            };
            if !named.contains(rel) {
                lost.push(SlotName(rel.to_string()));
            }
        }
        lost.sort();
        lost.dedup();
        Ok(lost)
    }

    /// The rows and the notes; an error when a newer Holon wrote one of them.
    async fn read_tables(&self, unread: &mut Unread) -> Result<Tables, RecordError> {
        let files = self.read_files(unread).await?;
        let mut slots = Vec::new();
        for row in self.rows("file_slot", &["name", "row"]).await? {
            let j = row_j::<SlotRowJ>(&row, "row")?;
            let name = need_text(&row, "name").and_then(|n| parse_slot(&n));
            slots.push((row, name.and_then(|n| Ok((n, j?)))));
        }
        let mut no_file = Vec::new();
        for row in self.rows("file_no_file", &["page", "row"]).await? {
            let j = row_j::<NoFileJ>(&row, "row")?;
            let page = uri_col(&row, "page");
            no_file.push((row, page.and_then(|p| Ok((p, j?)))));
        }
        let mut hidden = Vec::new();
        for row in self.rows("file_hidden", &["line", "row"]).await? {
            let j = row_j::<HiddenJ>(&row, "row")?;
            let line = uri_col(&row, "line");
            hidden.push((row, line.and_then(|l| j?.parse(l))));
        }
        let mut kept = Vec::new();
        for row in self.rows("file_kept", &["at", "row"]).await? {
            let j = row_j::<KeptJ>(&row, "row")?;
            let at = need_text(&row, "at").and_then(|at| parse_key(&at));
            kept.push((row, at.and_then(|at| j?.parse(at))));
        }
        let mut gone_together = Vec::new();
        for row in self.rows("file_gone_together", &["row"]).await? {
            let j = row_j::<GoneTogetherJ>(&row, "row")?;
            gone_together.push((row, j.and_then(GoneTogetherJ::parse)));
        }
        Ok(Tables {
            files,
            slots,
            no_file,
            hidden,
            kept,
            gone_together,
            notes: self.read_notes().await?,
        })
    }

    async fn read_files(&self, unread: &mut Unread) -> Result<FilesRead, RecordError> {
        let mut read = FilesRead::default();
        let mut sync = BTreeMap::new();
        for row in self.rows("file_sync", &["id", "record"]).await? {
            let record = row_j::<SyncJ>(&row, "record")?;
            let id = need_text(&row, "id").and_then(|id| match &record {
                Ok(SyncJ::Record(r)) if file_uri(&parse_key(&r.file)?).as_str() != id => {
                    Err(format!("the id {id:?} is not the id of {:?}", r.file))
                }
                _ => Ok(id),
            });
            let record = match record {
                Ok(SyncJ::Mark) if id.is_ok() => continue,
                Ok(SyncJ::Mark) => Err("a mark".to_string()),
                Ok(SyncJ::Record(r)) => match File::document_id_text(&r.page) {
                    Err(e)
                        if planted_faults::fault!(
                            "holon-file-sync-ports::rec-page-not-checked",
                            true,
                            false
                        ) =>
                    {
                        Err(format!("file_sync row: page {}: {e}", r.page))
                    }
                    _ => Ok(r),
                },
                Err(why) => Err(format!("file_sync row: {why}")),
            };
            read.rows += planted_faults::fault!(
                "holon-file-sync-ports::rec-only-file-rows-name-files",
                1,
                0
            );
            match id {
                Ok(id) => {
                    sync.insert(id, (row, record));
                }
                Err(why) => {
                    let what = format!("the name of a file_sync row cannot be read: {why}");
                    unread.lost("file_sync", &row, what);
                }
            }
        }
        let mut claims = Vec::new();
        for row in self.rows("file", &FILE_COLS).await? {
            read.rows += 1;
            match file_head(&row) {
                Ok((key, page)) => claims.push(Claim {
                    sync: sync.remove(file_uri(&key).as_str()),
                    row: Some(row),
                    key,
                    page,
                }),
                Err(why) => {
                    let what = format!("the file row {:?} cannot be read: {why}", row.get("id"));
                    if planted_faults::fault!(
                        "holon-file-sync-ports::damaged-file-row-stops-the-load",
                        false,
                        true
                    ) {
                        return Err(err(what));
                    }
                    unread.lost("file", &row, what);
                }
            }
        }
        for (id, (row, record)) in sync {
            match record {
                Ok(r)
                    if planted_faults::fault!(
                        "holon-file-sync-ports::rec-record-needs-its-file-row",
                        true,
                        false
                    ) =>
                {
                    claims.push(Claim {
                        key: parse_key(&r.file).expect("compared with the id"),
                        row: None,
                        page: None,
                        sync: Some((row, Ok(r))),
                    })
                }
                record => {
                    let what =
                        format!("the file_sync row {id} gives no record: {:?}", record.err());
                    unread.lost("file_sync", &row, what);
                }
            }
        }
        claims.sort_by(|a, b| {
            let rank = |c: &Claim| {
                let has_base = planted_faults::fault!(
                    "holon-file-sync-ports::rec-first-path-has-the-page",
                    c.has_base(),
                    true
                );
                (c.page.is_none(), !has_base, c.sync.is_none())
            };
            rank(a).cmp(&rank(b)).then_with(|| a.key.cmp(&b.key))
        });
        // Each page, and whether a `file` row names it.
        let mut pages: BTreeMap<PageId, bool> = BTreeMap::new();
        for Claim {
            key,
            row,
            page: page_of_row,
            sync,
        } in claims
        {
            read.named.push(key.clone());
            let page_of_sync = match &sync {
                Some((_, Ok(r))) => Some(r.page.clone()),
                _ => None,
            };
            let Some(page) = page_of_row.clone().or(page_of_sync) else {
                if let Some((row, Err(why))) = &sync {
                    unread.lost("file_sync", row, format!("{key:?} has no page, and {why}"));
                }
                continue;
            };
            let taken = pages.get(&page).copied().filter(|_| {
                planted_faults::fault!(
                    "holon-file-sync-ports::rec-two-records-of-one-page",
                    true,
                    false
                )
            });
            if let Some(by_file_row) = taken {
                let what = format!("{key:?} has no record: another file has its page {page}");
                match (&row, &sync) {
                    // The version before gave the page to the other file.
                    (_, Some((sync, _))) if page_of_row.is_none() && by_file_row => {
                        unread.goes("file_sync", sync);
                    }
                    // The version before let two files name one page.
                    (Some(row), None)
                        if planted_faults::fault!(
                            "holon-file-sync-ports::rec-second-file-of-an-older-page-is-told-as-damage",
                            true,
                            false
                        ) =>
                    {
                        unread.goes("file", row);
                    }
                    (Some(row), sync) if page_of_row.is_some() => {
                        unread.lost("file", row, what);
                        if let Some((sync, _)) = sync {
                            unread.goes("file_sync", sync);
                        }
                    }
                    (_, Some((sync, _))) => unread.lost("file_sync", sync, what),
                    (_, None) => unreachable!("its page is in one of its rows"),
                }
                continue;
            }
            pages.insert(page.clone(), page_of_row.is_some());
            let row = row.map(|row| old_row(&row));
            let said = match (row, sync.map(|(_, r)| r)) {
                (row, Some(Err(why))) => FileRows::Unreadable {
                    why,
                    read_only: row.map_or(Ok(Vec::new()), |r| r.read_only),
                },
                (None, Some(Ok(r))) => {
                    read.alone.push((key.clone(), r.clone()));
                    FileRows::Record(r)
                }
                (None, None) => unreachable!("a file without rows"),
                (Some(row), Some(Ok(r))) if belongs_to(&r, page_of_row.as_ref(), &row) => {
                    FileRows::Record(r)
                }
                (Some(row), record) => FileRows::Older {
                    row,
                    beside_record: record.is_some(),
                },
            };
            read.files.push((key, page, said));
        }
        Ok(read)
    }

    /// What the rows say, for a save after one that did not end well.
    async fn read_known(&self) -> Result<Known, RecordError> {
        let mut known = Known::default();
        let tables = self.read_tables(&mut Unread::default()).await?;
        let hidden = tables
            .hidden
            .into_iter()
            .filter_map(|r| readable("file_hidden", "line", r));
        known.hidden = hidden.map(|h| (h.line.clone(), h)).collect();
        let kept = tables
            .kept
            .into_iter()
            .filter_map(|r| readable("file_kept", "at", r));
        known.kept = kept.map(|k| (k.at.clone(), k)).collect();
        for (key, page, said) in tables.files.files {
            known.pages.insert(key.clone(), page);
            match said {
                FileRows::Record(row) => {
                    known.copies.insert(file_owner(&key), row.hashes());
                    known.files.insert(key, Saved::Record(row));
                }
                FileRows::Older {
                    beside_record: false,
                    ..
                } => {}
                FileRows::Older { .. } | FileRows::Unreadable { .. } => {
                    known.files.insert(key, Saved::NotKnown);
                }
            }
        }
        // The copies of a row that cannot be read stay until a load.
        for (name, j) in tables
            .slots
            .into_iter()
            .filter_map(|r| readable("file_slot", "name", r))
        {
            known.copies.insert(slot_owner(&name), base_hashes(&j.old));
        }
        for (page, j) in tables
            .no_file
            .into_iter()
            .filter_map(|r| readable("file_no_file", "page", r))
        {
            known
                .copies
                .insert(no_file_owner(&page), base_hashes(&j.base));
        }
        Ok(known)
    }

    async fn forget_the_records(&self) -> Result<(), RecordError> {
        let files = self.read_files(&mut Unread::default()).await?;
        self.mark_the_vault(&files)?;
        *self.known.lock().expect("known lock") = None;
        let tables: &[&str] = planted_faults::fault!(
            "holon-file-sync-ports::rec-the-records-of-the-old-store-count-after-a-join",
            &["file_sync", "file", "file_no_file", "file_gone_together"],
            &[]
        );
        let mut statements: Vec<_> = (tables.iter())
            .map(|table| (format!("DELETE FROM {table}"), Vec::new()))
            .collect();
        let flag = "INSERT INTO file_joined (one) VALUES (1) ON CONFLICT(one) DO NOTHING";
        statements.push((flag.to_string(), Vec::new()));
        self.commit(statements).await
    }

    async fn load_records(&self, hooks: Hooks) -> Result<Loaded, RecordError> {
        let mut steps = Steps { count: 0, hooks };
        let mut unread = Unread::default();
        let Tables {
            files,
            slots,
            no_file,
            hidden,
            kept,
            gone_together,
            notes,
        } = self.read_tables(&mut unread).await?;
        *self.known.lock().expect("known lock") = None;
        self.mark_the_vault(&files)?;
        let already_aside = match &notes {
            Err(why)
                if planted_faults::fault!(
                    "holon-file-sync-ports::rec-notes-go-aside-before-the-end",
                    false,
                    true
                ) =>
            {
                Some(self.move_notes_aside(why.clone()).await?)
            }
            _ => None,
        };
        let mut loaded = Loaded {
            joined: planted_faults::fault!(
                "holon-file-sync-ports::rec-a-restart-forgets-the-join",
                !self.rows("file_joined", &["one"]).await?.is_empty(),
                false
            ),
            ..Loaded::default()
        };
        let mut saved_files = Files::default();
        let mut copies = BTreeMap::new();
        let mut pages = BTreeMap::new();
        let mut older = BTreeSet::new();
        let live: Vec<EntityUri> = files.named.iter().map(file_uri).collect();
        for (key, page, said) in files.files {
            pages.insert(key.clone(), page.clone());
            if matches!(said, FileRows::Older { .. }) {
                older.insert(key.clone());
            }
            let read_only = match &said {
                FileRows::Record(row) => Ok(row.read_only().into_iter().cloned().collect()),
                FileRows::Older { row, .. } => row.read_only.clone(),
                FileRows::Unreadable { read_only, .. } => read_only.clone(),
            };
            let found = match said {
                FileRows::Record(row) => self
                    .record(&key, &row)
                    .await
                    .map(|r| (r, Some(Saved::Record(row)))),
                FileRows::Older { row, beside_record } => self
                    .older_version(&key, &page, &row)
                    .await
                    .map(|r| (r, beside_record.then_some(Saved::NotKnown))),
                FileRows::Unreadable { why, .. } => Err(why),
            };
            let (record, saved) = match found {
                Ok(found) => found,
                Err(why) => {
                    if planted_faults::fault!(
                        "holon-file-sync-ports::damaged-record-stops-the-load",
                        false,
                        true
                    ) {
                        return Err(err(why));
                    }
                    tracing::warn!("[RecordStore] the record of {key:?} cannot be read: {why}");
                    let (why, lines) = match read_only {
                        Ok(lines) => (why, lines),
                        Err(e) if e == why => (why, Vec::new()),
                        Err(e) => (format!("{why}; {e}"), Vec::new()),
                    };
                    let mut record = not_known(&key, &page, Reason(why));
                    if planted_faults::fault!(
                        "holon-file-sync-ports::rec-read-only-lines-of-a-damaged-record-go",
                        true,
                        false
                    ) {
                        record.lines = read_only_lines(&lines);
                    }
                    (record, Some(Saved::NotKnown))
                }
            };
            if let Some(Saved::Record(row)) = &saved {
                copies.insert(file_owner(&key), row.hashes());
            }
            if matches!(record.base, Base::NotKnown(_)) || matches!(saved, Some(Saved::NotKnown)) {
                unread.hold(file_owner(&key));
            }
            if let Some(saved) = saved {
                saved_files.insert(key, saved);
            }
            loaded.files.push(record);
        }
        let mut not_lost = Vec::new();
        for (row, read) in slots {
            let read = match read {
                Ok((name, j)) => self.slot(name, j).await,
                Err(why) => Err(why),
            };
            match read {
                Ok((slot, hashes)) => {
                    if matches!(slot.old, Base::NotKnown(_))
                        && planted_faults::fault!(
                            "holon-file-sync-ports::rec-only-files-hold-their-texts",
                            true,
                            false
                        )
                    {
                        unread.hold(slot_owner(&slot.name));
                    }
                    copies.insert(slot_owner(&slot.name), hashes);
                    loaded.slots.push(slot);
                }
                Err(why) => {
                    if planted_faults::fault!(
                        "holon-file-sync-ports::damaged-slot-row-stops-the-load",
                        false,
                        true
                    ) {
                        return Err(err(why));
                    }
                    let what = format!("the slot row {:?} cannot be read: {why}", row.get("name"));
                    if planted_faults::fault!(
                        "holon-file-sync-ports::rec-slot-damage-takes-the-base",
                        false,
                        true
                    ) {
                        for r in &mut loaded.files {
                            r.base = Base::NotKnown(Reason(what.clone()));
                        }
                    }
                    if planted_faults::fault!(
                        "holon-file-sync-ports::rec-slot-of-a-damaged-row-is-not-lost",
                        false,
                        true
                    ) {
                        not_lost.extend(need_text(&row, "name"));
                    }
                    unread.lost("file_slot", &row, what);
                }
            }
        }
        for (row, read) in no_file {
            let read = match read {
                Ok((page, j)) => self.no_file(page, j).await,
                Err(why) => Err(why),
            };
            match read {
                Ok((no_file, hashes)) => {
                    if matches!(no_file.base, Base::NotKnown(_))
                        && planted_faults::fault!(
                            "holon-file-sync-ports::rec-only-files-hold-their-texts",
                            true,
                            false
                        )
                    {
                        unread.hold(no_file_owner(&no_file.page));
                    }
                    copies.insert(no_file_owner(&no_file.page), hashes);
                    loaded.no_file.push(no_file);
                }
                Err(why) => {
                    let what = format!(
                        "the no-file row {:?} cannot be read: {why}",
                        row.get("page")
                    );
                    unread.lost("file_no_file", &row, what);
                }
            }
        }
        for (row, read) in hidden {
            match read {
                Ok(hidden) => loaded.hidden.push(hidden),
                Err(why) => {
                    let what = format!(
                        "the values of the deleted line {:?} cannot be read: {why}",
                        row.get("line")
                    );
                    unread.lost("file_hidden", &row, what);
                }
            }
        }
        for (row, read) in kept {
            match read {
                Ok(kept) => loaded.kept.push(kept),
                Err(why) => {
                    let what = format!(
                        "the row of the kept copy {:?} cannot be read: {why}",
                        row.get("at")
                    );
                    unread.lost("file_kept", &row, what);
                }
            }
        }
        for (row, read) in gone_together {
            match read {
                Ok(gone) => loaded.gone_together = gone,
                Err(why) => {
                    let what = format!("the pages whose files went together cannot be read: {why}");
                    unread.lost("file_gone_together", &row, what);
                }
            }
        }
        steps.next(Step::Sweep).await?;
        if !unread.any {
            self.sweep(&live, &copies, &unread.held).await?;
        }
        let named: BTreeSet<String> = loaded
            .slots
            .iter()
            .map(|s| s.name.0.clone())
            .chain(not_lost)
            .chain(
                loaded
                    .files
                    .iter()
                    .filter_map(|f| f.open_write.as_ref().map(|w| w.slot.0.clone())),
            )
            .collect();
        steps.next(Step::LostSlots).await?;
        for name in self.lost_slots(&named, &mut unread.told)? {
            let now = self.files.read_slot(&name).await;
            loaded.lost_slots.push(LostSlot { name, now });
        }
        self.bases_from_lost_slots(&mut loaded, &saved_files)
            .await?;
        self.complete_older_records(&mut loaded.files, &older)
            .await?;
        loaded.damaged = unread.told;
        let mut statements: Vec<_> = unread
            .gone
            .iter()
            .map(|(table, n)| {
                let sql = format!("DELETE FROM {table} WHERE rowid = ?");
                (sql, vec![turso::Value::Integer(*n)])
            })
            .collect();
        for (key, row) in &files.alone {
            statements.push(upsert_file(key, row)?);
        }
        steps.next(Step::NotesAside).await?;
        // What the load tells from here on, it tells one time: after the notes
        // are aside, nothing is an error.
        match notes {
            Ok(notes) => loaded.notes = notes,
            Err(_) if already_aside.is_some() => loaded.notes_lost = already_aside,
            Err(why) => loaded.notes_lost = Some(self.move_notes_aside(why).await?),
        }
        steps.next(Step::RemoveRows).await?;
        if !statements.is_empty()
            && let Err(e) = self.commit(statements).await
        {
            tracing::warn!("[RecordStore] the damaged rows stay until the next load: {e}");
        }
        *self.known.lock().expect("known lock") = Some(Known {
            files: saved_files,
            copies,
            pages,
            hidden: (loaded.hidden.iter())
                .map(|h| (h.line.clone(), h.clone()))
                .collect(),
            kept: (loaded.kept.iter())
                .map(|k| (k.at.clone(), k.clone()))
                .collect(),
        });
        Ok(loaded)
    }

    /// An older database names the text of a sync whose place went. That text
    /// can still stand in a slot that this database does not know.
    async fn bases_from_lost_slots(
        &self,
        loaded: &mut Loaded,
        saved: &Files,
    ) -> Result<(), RecordError> {
        let texts: BTreeMap<String, &Arc<str>> = (loaded.lost_slots.iter())
            .filter_map(|slot| match &slot.now {
                DiskSeen::Text(shown) => Some((BaseSidecars::hash(&shown.text), &shown.text)),
                _ => None,
            })
            .collect();
        for record in &mut loaded.files {
            let (Base::NotKnown(_), Some(Saved::Record(row))) =
                (&record.base, saved.map.get(&record.file))
            else {
                continue;
            };
            let BaseJ::Known { hash, .. } = &row.base else {
                continue;
            };
            // A lost text of the open write makes the base not known, too.
            let lost_write = row.open_write.is_some() && record.open_write.is_none();
            let found = planted_faults::fault!(
                "holon-file-sync-ports::rec-base-in-a-lost-slot-stays-not-known",
                texts.get(hash),
                None
            );
            let Some(text) = found.filter(|_| !lost_write) else {
                continue;
            };
            // The slot goes when its text is known, so the base needs its copy.
            let owner = file_owner(&record.file);
            if let Err(e) = self.write_copy(&owner, hash, text).await {
                tracing::warn!("[RecordStore] the text {hash} of {owner} stays in its slot: {e}");
                continue;
            }
            record.base = self
                .base(&owner, Some(&file_uri(&record.file)), &row.base)
                .await
                .map_err(err)?;
        }
        Ok(())
    }

    /// The record of a file that a version before this one saved: only the
    /// `file` row counts. An open `.intent` makes no open write: the mark
    /// `being_taken_in` keeps each replaced text.
    async fn older_version(
        &self,
        key: &FileKey,
        page: &PageId,
        row: &OldRow,
    ) -> Result<FileRecord, Bad> {
        let base_hash = row.base_hash.as_ref().map_err(Bad::clone)?.as_str();
        let base = if base_hash.is_empty() {
            // Only a sync gave the row its page, also when the file is refused
            // now.
            planted_faults::fault!(
                "holon-file-sync-ports::an-old-row-without-a-base-had-no-sync",
                Base::NotKnown(Reason(
                    "the version before saved no text of the last sync".to_string(),
                )),
                Base::None
            )
        } else {
            match self.bases.get(&file_uri(key), base_hash).await {
                Ok(Some(_))
                    if planted_faults::fault!(
                        "holon-file-sync-ports::old-base-not-known",
                        false,
                        true
                    ) =>
                {
                    Base::NotKnown(Reason(String::new()))
                }
                Ok(Some(text)) => Base::Known {
                    text: text.into(),
                    stamp: None,
                },
                Ok(None) => Base::NotKnown(Reason(format!(
                    "the base {base_hash} that the version before saved is not there, or has \
                     other bytes"
                ))),
                Err(e) => Base::NotKnown(Reason(format!("the base {base_hash}: {e}"))),
            }
        };
        let mut record = not_known(key, page, Reason(String::new()));
        if planted_faults::fault!(
            "holon-file-sync-ports::old-row-owes-work-without-its-text",
            matches!(base, Base::Known { .. }),
            true
        ) {
            record.owes = BTreeSet::from([Owed::Rows, Owed::Images]);
        }
        record.base = base;
        record.lines = read_only_lines(row.read_only.as_ref().map_err(Bad::clone)?);
        record.refusal = row
            .refusal
            .as_ref()
            .map_err(Bad::clone)?
            .as_ref()
            .map(|s| {
                let old: OldRefusal =
                    serde_json::from_str(s).map_err(|e| format!("ingest_refusal {s:?}: {e}"))?;
                Ok::<_, Bad>(Refusal {
                    cause: Cause::NoPage(Reason(old.reason)),
                    saw: None,
                    names: BTreeSet::new(),
                    page: None,
                })
            })
            .transpose()?;
        Ok(record)
    }

    /// What only the rows of the lines tell about a record of the version
    /// before.
    ///
    /// The id of a code block that has none in its text. Without it, a block
    /// that Holon has with another text is a new line, and stands twice.
    ///
    /// That version left a line that the user copied in both files, and in both
    /// bases. Without the mark, the line looks as if Holon moved it away.
    ///
    /// shortcut: a line that Holon moved, with a stop between the writes of its
    /// two files, leaves the same rows and gets the mark too; it then stays as
    /// a second line. A version that saves its moves can tell the two.
    async fn complete_older_records(
        &self,
        files: &mut [FileRecord],
        older: &BTreeSet<FileKey>,
    ) -> Result<(), RecordError> {
        if older.is_empty() {
            return Ok(());
        }
        let mut parents = BTreeMap::new();
        for row in self.rows("block_raw", &["id", "parent_id"]).await? {
            let id = need_text(&row, "id").map_err(err)?;
            parents.insert(id, text_col(&row, "parent_id").map_err(err)?);
        }
        let format = OrgFormat::default();
        // `None`: the base is not known, so the page can have each line.
        let named: BTreeMap<String, Option<BTreeSet<LineId>>> = (files.iter())
            .map(|record| {
                let ids = match &record.base {
                    Base::Known { text, .. } => Some(format.ids_in(text)),
                    Base::None | Base::NotKnown(_) => None,
                };
                (record.page.as_str().to_string(), ids)
            })
            .collect();
        for record in files.iter_mut().filter(|r| older.contains(&r.file)) {
            let lines = named[record.page.as_str()].iter().flatten();
            for line in lines.filter(|line| !named.contains_key(line.as_str())) {
                let is_copy = home_of(line.as_str(), &parents, &named).is_some_and(|home| {
                    home != record.page.as_str()
                        && named[home].as_ref().is_none_or(|ids| ids.contains(line))
                });
                if planted_faults::fault!(
                    "holon-file-sync-ports::a-copied-line-of-an-older-vault-has-no-mark",
                    is_copy,
                    false
                ) {
                    record.lines.entry(line.clone()).or_insert(LineMark::Copy);
                }
            }
            let Base::Known { text, .. } = &record.base else {
                continue;
            };
            if !is_org(&record.file) {
                continue;
            }
            match format.parse_with_older_ids(&record.file, text) {
                Ok((_, mut ids)) => {
                    ids.retain(|new| {
                        home_of(new.id.as_str(), &parents, &named) == Some(record.page.as_str())
                    });
                    record.new_ids = ids;
                }
                // The take-in parses the same text and tells the user.
                Err(Reason(why)) => tracing::warn!(
                    "[RecordStore] no ids for the code blocks of {}: {why}",
                    record.file.as_str()
                ),
            }
        }
        Ok(())
    }

    async fn commit(
        &self,
        statements: Vec<(String, Vec<turso::Value>)>,
    ) -> Result<(), RecordError> {
        self.db.transaction(statements).await.map_err(err)
    }
}

/// The page of `named` that has this line in Holon.
fn home_of<'a>(
    line: &'a str,
    parents: &'a BTreeMap<String, Option<String>>,
    named: &BTreeMap<String, Option<BTreeSet<LineId>>>,
) -> Option<&'a str> {
    // The root of the table is its own parent.
    let mut seen = BTreeSet::new();
    std::iter::successors(Some(line), |id| parents.get(*id)?.as_deref())
        .take_while(|id| seen.insert(*id))
        .find(|id| named.contains_key(*id))
}

impl SyncRow {
    fn read_only(&self) -> Vec<&EntityUri> {
        let lines = self.lines.iter();
        lines
            .filter(|(_, mark)| *mark == LineMarkJ::ReadOnly)
            .map(|(line, _)| line)
            .collect()
    }

    /// Every text that the rows of this file name.
    fn hashes(&self) -> BTreeSet<String> {
        let mut all = self.copies();
        all.extend(base_hashes(&self.base));
        if let Some(w) = &self.open_write {
            all.extend(change_hashes(&w.change));
        }
        all
    }

    /// The texts that have no place of their own beside `<key>` and
    /// `<key>.intent`, so their copy stays.
    fn copies(&self) -> BTreeSet<String> {
        match self.open_write.as_ref().map(|w| &w.change) {
            Some(ChangeJ::Exchange { expect, .. } | ChangeJ::Remove { expect, .. }) => {
                BTreeSet::from([expect.hash.clone()])
            }
            _ => BTreeSet::new(),
        }
    }
}

const FILE_COLS: [&str; 7] = [
    "id",
    "name",
    "parent_id",
    "document_id",
    "read_only_blocks",
    "base_hash",
    "ingest_refusal",
];

/// The JSON of a row; the outer error is a row of a newer Holon.
fn row_j<T: serde::de::DeserializeOwned>(
    row: &StorageEntity,
    col: &str,
) -> Result<Result<T, Bad>, RecordError> {
    match need_text(row, col) {
        Ok(text) => from_json(text.as_bytes()).map_err(err),
        Err(why) => Ok(Err(why)),
    }
}

fn uri_col(row: &StorageEntity, col: &str) -> Result<EntityUri, Bad> {
    EntityUri::parse(&need_text(row, col)?).map_err(|e| e.to_string())
}

fn old_row(row: &StorageEntity) -> OldRow {
    let read_only = || match text_col(row, "read_only_blocks")? {
        Some(s) if !s.is_empty() => {
            let ids: Vec<String> =
                serde_json::from_str(&s).map_err(|e| format!("read_only_blocks {s:?}: {e}"))?;
            ids.iter()
                .map(|b| EntityUri::parse(b).map_err(|e| e.to_string()))
                .collect::<Result<_, _>>()
        }
        _ => Ok(Vec::new()),
    };
    OldRow {
        read_only: read_only(),
        base_hash: text_col(row, "base_hash").map(Option::unwrap_or_default),
        refusal: text_col(row, "ingest_refusal"),
    }
}

/// Whether the `file` row is the copy of the record. A column that cannot be
/// read says nothing else than the record.
fn belongs_to(record: &SyncRow, page: Option<&PageId>, row: &OldRow) -> bool {
    let lines = |l: Vec<&EntityUri>| l.into_iter().cloned().collect::<BTreeSet<_>>();
    let damaged = |_: &Bad| {
        planted_faults::fault!(
            "holon-file-sync-ports::rec-damaged-copy-takes-the-record",
            true,
            false
        )
    };
    let same_base = |h: &String| record.base.hash() == h;
    let same_lines = |l: &Vec<EntityUri>| lines(record.read_only()) == lines(l.iter().collect());
    let is_copy = page == Some(&record.page)
        && row.base_hash.as_ref().map_or_else(damaged, same_base)
        && row.read_only.as_ref().map_or_else(damaged, same_lines);
    planted_faults::fault!(
        "holon-file-sync-ports::rec-base-of-another-version-is-taken",
        is_copy,
        true
    )
}

/// The key of a `file` row and the page it names.
fn file_head(row: &StorageEntity) -> Result<(FileKey, Option<PageId>), Bad> {
    let id = need_text(row, "id")?;
    let key = key_of_row(&need_text(row, "name")?, &need_text(row, "parent_id")?)?;
    if file_uri(&key).as_str() != id {
        return Err(format!("the id {id:?} is not the id of the path {key:?}"));
    }
    let page = text_col(row, "document_id")?
        .map(|d| File::parse_document_id(&d).map_err(|e| e.to_string()))
        .transpose()?;
    Ok((key, page))
}

fn base_hashes(b: &BaseJ) -> BTreeSet<String> {
    match b {
        BaseJ::Known { hash, .. } => BTreeSet::from([hash.clone()]),
        _ => BTreeSet::new(),
    }
}

fn change_hashes(c: &ChangeJ) -> Vec<String> {
    match c {
        ChangeJ::New { text, .. } => vec![text.hash.clone()],
        ChangeJ::Exchange { expect, text, .. } => vec![expect.hash.clone(), text.hash.clone()],
        ChangeJ::Remove { expect, .. } => vec![expect.hash.clone()],
    }
}

fn read_only_lines(lines: &[EntityUri]) -> BTreeMap<EntityUri, LineMark> {
    let lines = lines.iter();
    lines.map(|l| (l.clone(), LineMark::ReadOnly)).collect()
}

/// A record whose saved parts cannot all be read: nothing in it allows a
/// deletion.
fn not_known(key: &FileKey, page: &PageId, why: Reason) -> FileRecord {
    FileRecord {
        file: key.clone(),
        page: page.clone(),
        base: Base::NotKnown(why),
        base_young: true,
        base_file: None,
        folder: None,
        store: None,
        stored: None,
        paired: false,
        format: None,
        saved: None,
        over: BTreeMap::new(),
        being_taken_in: Some(TakenText::NotKnown),
        old_title: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        home_unread: false,
        waits: Vec::new(),
        // Rows and images need the text; the next take-in orders its own.
        owes: BTreeSet::new(),
    }
}

#[derive(serde::Deserialize)]
struct OldRefusal {
    reason: String,
}

impl Inner {
    async fn save_changes(
        &self,
        changes: &[RecordChange],
        hooks: Hooks,
    ) -> Result<(), RecordError> {
        let mut steps = Steps { count: 0, hooks };
        self.need_the_mark()?;
        let in_memory = self.known.lock().expect("known lock").take();
        let mut known = match in_memory {
            Some(mut known) => {
                known.files.touched = 0;
                known
            }
            None => self.read_known().await?,
        };
        let files = &mut known.files;
        if planted_faults::fault!(
            "holon-file-sync-ports::rec-save-copies-the-memory",
            false,
            true
        ) {
            for key in files.map.keys().cloned().collect::<Vec<_>>() {
                let saved = files.remove(&key).expect("a key of the map");
                files.insert(key, saved);
            }
        }
        let at_millis = self.clock.now_millis();
        let mut texts = Texts::default();
        let mut statements = Vec::new();
        let mut notes = None;
        // Per changed owner: the texts its rows name after the save, and which
        // of them keep a copy.
        let mut named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut kept: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut places = Places::new();
        for change in changes {
            match change {
                RecordChange::Mark {
                    file: key,
                    text,
                    old_title,
                } => match files.get_mut(key) {
                    Some(Saved::Record(row)) => {
                        row.being_taken_in = Some(planted_faults::fault!(
                            "holon-file-sync-ports::rec-mark-loses-its-text",
                            *text,
                            TakenText::NotKnown
                        ));
                        if old_title.is_some() {
                            row.old_title = planted_faults::fault!(
                                "holon-file-sync-ports::rec-mark-loses-its-title",
                                old_title.clone(),
                                None
                            );
                        }
                        statements.push(upsert_sync(key, row)?);
                    }
                    // It loads as being taken in already.
                    Some(Saved::NotKnown)
                        if planted_faults::fault!(
                            "holon-file-sync-ports::rec-mark-makes-a-damaged-base-known",
                            true,
                            false
                        ) => {}
                    None if planted_faults::fault!(
                        "holon-file-sync-ports::mark-without-record-is-an-error",
                        false,
                        true
                    ) =>
                    {
                        return Err(err(format!(
                            "Mark of {key:?}: no record of this file is saved"
                        )));
                    }
                    None | Some(Saved::NotKnown) => statements.push(insert_mark(key)?),
                },
                RecordChange::OtherMarks(other) => match files.get_mut(&other.file) {
                    Some(Saved::Record(row)) => {
                        learn(row, other)?;
                        statements.push(upsert_file(&other.file, row)?);
                        statements.push(upsert_sync(&other.file, row)?);
                    }
                    None | Some(Saved::NotKnown) => {}
                },
                RecordChange::Record(r) => {
                    let row = sync_row(r, &mut texts);
                    let mut base = match &r.base {
                        Base::Known { text, .. } => Some(text.clone()),
                        Base::None | Base::NotKnown(_) => None,
                    };
                    let intent = r
                        .open_write
                        .as_ref()
                        .and_then(|w| new_text(&w.change))
                        .cloned();
                    let owner = file_owner(&r.file);
                    // A program that syncs the vault sends each written file.
                    if let BaseJ::Known { hash, .. } = &row.base
                        && planted_faults::fault!(
                            "holon-file-sync-ports::rec-an-equal-base-is-written-again",
                            matches!(self.bases.get(&file_uri(&r.file), hash).await, Ok(Some(_))),
                            false
                        )
                    {
                        base = None;
                        if !row.copies().contains(hash) {
                            texts.copies.remove(&(owner.clone(), hash.clone()));
                        }
                    }
                    let before = files.insert(r.file.clone(), Saved::Record(Box::new(row.clone())));
                    let equal = matches!(&before, Some(Saved::Record(old)) if **old == row);
                    if equal
                        && base.is_none()
                        && intent.is_none()
                        && planted_faults::fault!(
                            "holon-file-sync-ports::rec-an-equal-record-is-saved-again",
                            true,
                            false
                        )
                    {
                        continue;
                    }
                    statements.push(upsert_file(&r.file, &row)?);
                    statements.push(upsert_sync(&r.file, &row)?);
                    named.insert(owner.clone(), row.hashes());
                    let keep = not_known_base(&row.base);
                    keep_copies(&mut kept, owner, &row.base, row.copies());
                    known.pages.insert(r.file.clone(), r.page.clone());
                    place(&mut places, &r.file, before, base, intent, keep);
                }
                RecordChange::End { file: key, page }
                    if known.pages.get(key).is_some_and(|p| p != page)
                        && planted_faults::fault!(
                            "holon-file-sync-ports::rec-end-takes-the-record-of-another-page",
                            true,
                            false
                        ) => {}
                RecordChange::End { file: key, page: _ } => {
                    let id = file_uri(key);
                    for table in ["file_sync", "file"] {
                        statements.push((
                            format!("DELETE FROM {table} WHERE id = ?"),
                            vec![tv(id.as_str())],
                        ));
                    }
                    named.insert(file_owner(key), BTreeSet::new());
                    kept.insert(file_owner(key), BTreeSet::new());
                    let before = files.remove(key);
                    known.pages.remove(key);
                    place(&mut places, key, before, None, None, false);
                }
                RecordChange::Slot(s) => {
                    let SlotRow {
                        name,
                        page,
                        file,
                        old,
                        new_ids,
                        decided,
                        came_off,
                        changed,
                        back,
                        pasted,
                        copies,
                        store,
                        was_page_for,
                        holds,
                        read,
                    } = s;
                    let owner = slot_owner(name);
                    let old = texts.base_j(&owner, old);
                    named.insert(owner.clone(), base_hashes(&old));
                    keep_copies(&mut kept, owner, &old, base_hashes(&old));
                    let j = SlotRowJ {
                        page: page.clone(),
                        file: file.as_str().to_string(),
                        old,
                        decided: ((&decided.0).into(), hash_hex(&decided.1)),
                        came_off: came_off.0,
                        changed: changed.map(|t| t.0),
                        back: planted_faults::fault!(
                            "holon-file-sync-ports::rec-slot-back-not-saved",
                            back.clone(),
                            BTreeSet::new()
                        ),
                        pasted: planted_faults::fault!(
                            "holon-file-sync-ports::rec-slot-pasted-not-saved",
                            pasted.clone(),
                            BTreeSet::new()
                        ),
                        copies: planted_faults::fault!(
                            "holon-file-sync-ports::rec-slot-copies-not-saved",
                            copies.clone(),
                            BTreeSet::new()
                        ),
                        holds: planted_faults::fault!(
                            "holon-file-sync-ports::rec-slot-holds-not-saved",
                            holds.into(),
                            HoldsJ::Own
                        ),
                        read: planted_faults::fault!(
                            "holon-file-sync-ports::rec-slot-read-not-saved",
                            read.as_ref()
                                .map(|(stamp, hash)| (stamp.into(), hash_hex(hash))),
                            None
                        ),
                        store: store.as_ref().map(|v| v.0.clone()),
                        new_ids: planted_faults::fault!(
                            "holon-file-sync-ports::rec-slot-new-ids-not-saved",
                            new_ids.iter().map(NewIdJ::from).collect(),
                            Vec::new()
                        ),
                        was_page_for_ns: dur_ns(was_page_for),
                    };
                    statements.push((
                        "INSERT INTO file_slot (name, row) VALUES (?, ?) \
                         ON CONFLICT(name) DO UPDATE SET row = excluded.row"
                            .to_string(),
                        vec![tv(name.0.clone()), tv(to_json(&j).map_err(err)?)],
                    ));
                }
                RecordChange::EndSlot(name) => {
                    named.insert(slot_owner(name), BTreeSet::new());
                    kept.insert(slot_owner(name), BTreeSet::new());
                    statements.push((
                        "DELETE FROM file_slot WHERE name = ?".to_string(),
                        vec![tv(name.0.clone())],
                    ));
                }
                RecordChange::NoFile(n) => {
                    let NoFile {
                        page,
                        why,
                        base,
                        base_file,
                        lines,
                        store,
                        state,
                    } = n;
                    let owner = no_file_owner(page);
                    let base = texts.base_j(&owner, base);
                    named.insert(owner.clone(), base_hashes(&base));
                    keep_copies(&mut kept, owner, &base, base_hashes(&base));
                    let j = NoFileJ {
                        why: match why {
                            WhyNoFile::GoneWithNews => WhyNoFileJ::GoneWithNews,
                            WhyNoFile::Replaced { by, at } => WhyNoFileJ::Replaced {
                                by: by.clone(),
                                at: at.as_str().to_string(),
                            },
                            WhyNoFile::Going { at } => WhyNoFileJ::Going {
                                at: at.as_str().to_string(),
                            },
                        },
                        base,
                        base_file: base_file.as_str().to_string(),
                        lines: planted_faults::fault!(
                            "holon-file-sync-ports::rec-no-file-lines-not-saved",
                            marks_j(lines),
                            Vec::new()
                        ),
                        store: planted_faults::fault!(
                            "holon-file-sync-ports::rec-no-file-store-not-saved",
                            store.as_ref().map(|v| v.0.clone()),
                            None
                        ),
                        state: planted_faults::fault!(
                            "holon-file-sync-ports::rec-no-file-state-not-saved",
                            state.as_ref().map(hash_hex),
                            None
                        ),
                    };
                    statements.push((
                        "INSERT INTO file_no_file (page, row) VALUES (?, ?) \
                         ON CONFLICT(page) DO UPDATE SET row = excluded.row"
                            .to_string(),
                        vec![tv(page.as_str()), tv(to_json(&j).map_err(err)?)],
                    ));
                }
                RecordChange::EndNoFile(page) => {
                    named.insert(no_file_owner(page), BTreeSet::new());
                    kept.insert(no_file_owner(page), BTreeSet::new());
                    statements.push((
                        "DELETE FROM file_no_file WHERE page = ?".to_string(),
                        vec![tv(page.as_str())],
                    ));
                }
                RecordChange::Hidden(hidden) => {
                    let (line, row) = HiddenJ::of(hidden);
                    let newer = known
                        .hidden
                        .get(line)
                        .is_none_or(|old| hidden.replaces(old));
                    if newer
                        || planted_faults::fault!(
                            "holon-file-sync-ports::rec-late-hidden-row-lands",
                            false,
                            true
                        )
                    {
                        statements.push((
                            "INSERT INTO file_hidden (line, row) VALUES (?, ?) \
                             ON CONFLICT(line) DO UPDATE SET row = excluded.row"
                                .to_string(),
                            vec![tv(line.as_str()), tv(to_json(&row).map_err(err)?)],
                        ));
                        known.hidden.insert(line.clone(), hidden.clone());
                    }
                }
                RecordChange::EndHidden { line, at } => {
                    let same = known.hidden.get(line).is_some_and(|h| h.at == *at);
                    if same
                        || planted_faults::fault!(
                            "holon-file-sync-ports::rec-end-hidden-takes-each-time",
                            false,
                            true
                        )
                    {
                        known.hidden.remove(line);
                        statements.push((
                            "DELETE FROM file_hidden WHERE line = ?".to_string(),
                            vec![tv(line.as_str())],
                        ));
                    }
                }
                RecordChange::Kept(kept) => {
                    let kept = planted_faults::fault!(
                        "holon-file-sync-ports::rec-kept-row-replaces-the-old-one",
                        kept.clone().over(known.kept.get(&kept.at)),
                        kept.clone()
                    );
                    let (at, row) = KeptJ::of(&kept);
                    statements.push((
                        "INSERT INTO file_kept (at, row) VALUES (?, ?) \
                         ON CONFLICT(at) DO UPDATE SET row = excluded.row"
                            .to_string(),
                        vec![tv(at.as_str()), tv(to_json(&row).map_err(err)?)],
                    ));
                    known.kept.insert(kept.at.clone(), kept);
                }
                RecordChange::EndKept { copy, saved } => {
                    let same = known.kept.get(copy).is_some_and(|k| k.saved == *saved);
                    if planted_faults::fault!(
                        "holon-file-sync-ports::rec-end-kept-takes-each-time",
                        same,
                        true
                    ) {
                        known.kept.remove(copy);
                        statements.push((
                            "DELETE FROM file_kept WHERE at = ?".to_string(),
                            vec![tv(copy.as_str())],
                        ));
                    }
                }
                RecordChange::JoinRead => {
                    statements.push(("DELETE FROM file_joined".to_string(), Vec::new()));
                }
                RecordChange::GoneTogether(gone) => {
                    let row = GoneTogetherJ::from(gone);
                    statements.push((
                        "INSERT INTO file_gone_together (one, row) VALUES (1, ?) \
                         ON CONFLICT(one) DO UPDATE SET row = excluded.row"
                            .to_string(),
                        vec![tv(to_json(&row).map_err(err)?)],
                    ));
                }
                RecordChange::Notes(n) => notes = Some(n),
                // The history table has no place for the number of the change:
                // one create event for each page.
                RecordChange::History { page, no: _ } => {
                    statements.push(history_statement(page, at_millis)?)
                }
            }
        }

        *self.cost.lock().expect("cost lock") = SaveCost {
            statements: statements.len(),
            records: known.files.touched,
        };

        let mut written: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for ((owner, hash), text) in &texts.copies {
            if !named.get(owner).is_some_and(|n| n.contains(hash)) {
                continue;
            }
            // A program that syncs the vault sends each written file.
            let on_disk = self.copy(owner, hash).await;
            if !matches!(on_disk, Ok(Some(old)) if old == **text) {
                steps.next(Step::WriteText).await?;
                self.write_copy(owner, hash, text)
                    .await
                    .map_err(|e| err(format!("the text {hash} of {owner}: {e}")))?;
            }
            written
                .entry(owner.clone())
                .or_default()
                .insert(hash.clone());
        }
        let notes_late =
            planted_faults::fault!("holon-file-sync-ports::notes-after-the-commit", false, true);
        // A removed note goes only when the commit is done.
        let mut removed = Vec::new();
        if let Some(notes) = notes.filter(|_| !notes_late) {
            steps.next(Step::WriteNotes).await?;
            let old = match self.read_notes().await? {
                Ok(old) => old,
                Err(why) => {
                    let why = self.move_notes_aside(why).await?;
                    tracing::warn!("[RecordStore] before a save: {}", why.0);
                    Vec::new()
                }
            };
            if planted_faults::fault!(
                "holon-file-sync-ports::rec-removed-note-goes-before-the-commit",
                true,
                false
            ) {
                removed.extend(old.into_iter().filter(|n| !notes.contains(n)));
            }
            self.write_notes(notes.iter().chain(&removed)).await?;
        }
        steps.next(Step::Commit).await?;
        if !statements.is_empty() {
            self.commit(statements).await?;
        }
        if let Some(notes) = notes.filter(|_| notes_late) {
            steps.next(Step::WriteNotes).await?;
            self.write_notes(notes.iter()).await?;
        }
        if let Some(notes) = notes.filter(|_| !removed.is_empty()) {
            steps.next(Step::AfterCommit).await?;
            if let Err(e) = self.write_notes(notes.iter()).await {
                tracing::warn!("[RecordStore] after the commit, removed notes stay: {e}");
            }
        }
        for (owner, hashes) in written {
            known.copies.entry(owner).or_default().extend(hashes);
        }
        self.after_commit(&mut steps, &places, &kept, &mut known.copies)
            .await?;
        *self.known.lock().expect("known lock") = Some(known);
        Ok(())
    }

    /// Puts the base and the new text of an open write where the version
    /// before has them, then removes the copies that no row needs. The save
    /// is done when this begins: a failure here leaves only copies that a
    /// load does not need, so it is told and not returned.
    async fn after_commit(
        &self,
        steps: &mut Steps,
        places: &Places,
        kept: &BTreeMap<String, BTreeSet<String>>,
        copies: &mut BTreeMap<String, BTreeSet<String>>,
    ) -> Result<(), RecordError> {
        let mut failed: BTreeSet<String> = BTreeSet::new();
        for (key, place) in places {
            let uri = file_uri(key);
            let mut results = Vec::new();
            if let Some(text) = &place.base {
                steps.next(Step::AfterCommit).await?;
                results.push(self.write_base(&uri, text).await);
            }
            if let Some(text) = &place.intent {
                steps.next(Step::AfterCommit).await?;
                results.push(self.write_intent(&uri, text).await);
            } else if place.had_intent && !place.keep {
                steps.next(Step::AfterCommit).await?;
                results.push(gone_is_fine(self.bases.drop_intent(&uri).await));
            }
            for r in results {
                if let Err(e) = r {
                    tracing::warn!("[RecordStore] after the commit, the texts of {key:?}: {e}");
                    failed.insert(file_owner(key));
                }
            }
        }
        for (owner, keep) in kept {
            // A text whose own place could not be written keeps its copy.
            if failed.contains(owner)
                && planted_faults::fault!(
                    "holon-file-sync-ports::rec-copy-goes-though-its-place-failed",
                    true,
                    false
                )
            {
                continue;
            }
            let on_disk = copies.entry(owner.clone()).or_default();
            let gone: Vec<String> = on_disk.difference(keep).cloned().collect();
            for hash in gone {
                steps.next(Step::AfterCommit).await?;
                match self.drop_copy(owner, &hash).await {
                    Ok(()) => {
                        on_disk.remove(&hash);
                    }
                    Err(e) => tracing::warn!(
                        "[RecordStore] after the commit, the copy {hash} of {owner}: {e}"
                    ),
                }
            }
        }
        Ok(())
    }
}

/// A copy that is not there is what its removal wants.
fn gone_is_fine(r: std::io::Result<()>) -> std::io::Result<()> {
    match r {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        r => r,
    }
}
