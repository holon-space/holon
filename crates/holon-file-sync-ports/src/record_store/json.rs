//! The JSON form of the rows of `file_sync`, `file_slot` and `file_no_file`,
//! and of the entries of the notes file. A text is held by its hash; the text
//! itself is a file in the bases.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Component;
use std::path::Path;
use std::time::Duration;

use holon_api::BlockWire;
use holon_api::EntityUri;
use holon_api::QuantityCell;
use holon_api::RemovedTag;
use holon_api::Value;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::record::Cause;
use holon_file_sync::record::LineNote;
use holon_file_sync::record::NewId;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::Owed;
use holon_file_sync::record::Refusal;
use holon_file_sync::record::Row;
use holon_file_sync::record::SourceLeft;
use holon_file_sync::record::TakenText;
use holon_file_sync::record::Wait;
use holon_file_sync::record::Wrote;
use holon_file_sync::store_port::MovedFrom;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_filesystem::fs_port::atomic_temp_target;
use holon_filesystem::state_dir::VAULT_STATE_DIR;
use holon_filesystem::undone_deletions_file::UndoneDeletionRecord;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::Error;

/// A wrong value in a stored row.
pub type Bad = String;

/// The version of the JSON of this file. A new kind or field that a program of
/// this version cannot read needs the next number.
const VERSION: u64 = 1;

#[derive(Serialize, Deserialize)]
struct Versioned<T> {
    v: u64,
    row: T,
}

#[derive(Deserialize)]
struct OnlyVersion {
    v: u64,
}

pub fn to_json<T: Serialize>(row: &T) -> serde_json::Result<String> {
    serde_json::to_string(&Versioned { v: VERSION, row })
}

/// The row in `json`, or why it is damaged. The outer error: a newer Holon
/// wrote it, so nothing may be changed.
pub fn from_json<T: serde::de::DeserializeOwned>(json: &[u8]) -> Result<Result<T, Bad>, Bad> {
    let v = match serde_json::from_slice::<OnlyVersion>(json) {
        Ok(OnlyVersion { v }) => v,
        Err(_)
            if planted_faults::fault!(
                "holon-file-sync-ports::rec-row-without-a-number-is-read",
                false,
                true
            ) =>
        {
            #[derive(Deserialize)]
            struct AnyVersion<T> {
                row: T,
            }
            let any = serde_json::from_slice::<AnyVersion<T>>(json);
            return Ok(any.map(|a| a.row).map_err(|e| e.to_string()));
        }
        Err(e) => return Ok(Err(e.to_string())),
    };
    if v > VERSION
        && planted_faults::fault!(
            "holon-file-sync-ports::rec-newer-row-is-damaged",
            true,
            false
        )
    {
        return Err(format!(
            "a newer Holon wrote this (version {v}, this one knows {VERSION}); nothing was changed"
        ));
    }
    if v != VERSION {
        return Ok(Err(format!("no Holon wrote the version {v}")));
    }
    Ok(serde_json::from_slice::<Versioned<T>>(json)
        .map(|r| r.row)
        .map_err(|e| e.to_string()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StampJ {
    modified_ns: String,
    size: u64,
    inode: u64,
}

impl From<&Stamp> for StampJ {
    fn from(s: &Stamp) -> Self {
        Self {
            modified_ns: s.modified_ns.to_string(),
            size: s.size,
            inode: s.inode,
        }
    }
}

impl StampJ {
    pub fn parse(&self) -> Result<Stamp, Bad> {
        Ok(Stamp {
            modified_ns: self
                .modified_ns
                .parse()
                .map_err(|e| format!("stamp time {:?}: {e}", self.modified_ns))?,
            size: self.size,
            inode: self.inode,
        })
    }
}

/// A text by the hash of its bytes (the hash of the bases), and the stamp it
/// was read with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShownJ {
    pub hash: String,
    pub stamp: StampJ,
}

/// A text by its hash, without a stamp.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextJ {
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BaseJ {
    Known { hash: String, stamp: Option<StampJ> },
    None,
    NotKnown(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ChangeJ {
    New {
        path: String,
        text: TextJ,
    },
    Exchange {
        path: String,
        expect: ShownJ,
        text: TextJ,
    },
    Remove {
        path: String,
        expect: ShownJ,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenWriteJ {
    pub change: ChangeJ,
    pub lines: BTreeSet<EntityUri>,
    pub slot: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaceJ {
    parent: EntityUri,
    after: Option<EntityUri>,
}

/// [`Value`] with its kind written out: the own JSON of `Value` reads a
/// `DateTime` and a `Json` back as a `String`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum ValueJ {
    Removed,
    Quantity(QuantityCell),
    String(String),
    Integer(i64),
    Float(#[serde(serialize_with = "finite")] f64),
    Boolean(bool),
    DateTime(String),
    Json(String),
    Array(Vec<ValueJ>),
    Object(BTreeMap<String, ValueJ>),
    Null,
}

/// `serde_json` writes any other number as `null`.
fn finite<S: serde::Serializer>(f: &f64, s: S) -> Result<S::Ok, S::Error> {
    if !f.is_finite() {
        return Err(serde::ser::Error::custom(format!(
            "the property value {f} is not finite"
        )));
    }
    s.serialize_f64(*f)
}

impl From<&Value> for ValueJ {
    fn from(v: &Value) -> Self {
        match v {
            Value::Removed(RemovedTag) => Self::Removed,
            Value::Quantity(q) => Self::Quantity(q.clone()),
            Value::String(s) => Self::String(s.clone()),
            Value::Integer(i) => Self::Integer(*i),
            Value::Float(f) => Self::Float(*f),
            Value::Boolean(b) => Self::Boolean(*b),
            Value::DateTime(s) => planted_faults::fault!(
                "holon-file-sync-ports::rec-line-values-lose-their-kind",
                Self::DateTime(s.clone()),
                Self::String(s.clone())
            ),
            Value::Json(s) => Self::Json(s.clone()),
            Value::Array(items) => Self::Array(items.iter().map(Self::from).collect()),
            Value::Object(map) => {
                Self::Object(map.iter().map(|(k, v)| (k.clone(), v.into())).collect())
            }
            Value::Null => Self::Null,
        }
    }
}

impl From<ValueJ> for Value {
    fn from(v: ValueJ) -> Self {
        match v {
            ValueJ::Removed => Self::Removed(RemovedTag),
            ValueJ::Quantity(q) => Self::Quantity(q),
            ValueJ::String(s) => Self::String(s),
            ValueJ::Integer(i) => Self::Integer(i),
            ValueJ::Float(f) => Self::Float(f),
            ValueJ::Boolean(b) => Self::Boolean(b),
            ValueJ::DateTime(s) => Self::DateTime(s),
            ValueJ::Json(s) => Self::Json(s),
            ValueJ::Array(items) => Self::Array(items.into_iter().map(Self::from).collect()),
            ValueJ::Object(map) => {
                Self::Object(map.into_iter().map(|(k, v)| (k, v.into())).collect())
            }
            ValueJ::Null => Self::Null,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredBlockJ {
    /// Without its properties.
    block: BlockWire,
    properties: BTreeMap<String, ValueJ>,
    place: PlaceJ,
}

impl From<&StoredBlock> for StoredBlockJ {
    fn from(b: &StoredBlock) -> Self {
        let mut block = BlockWire::from(&b.block);
        let properties = std::mem::take(&mut block.properties);
        Self {
            block,
            properties: properties
                .iter()
                .map(|(k, v)| (k.clone(), v.into()))
                .collect(),
            place: PlaceJ {
                parent: b.place.parent.clone(),
                after: b.place.after.clone(),
            },
        }
    }
}

impl From<StoredBlockJ> for StoredBlock {
    fn from(b: StoredBlockJ) -> Self {
        let properties = b.properties.into_iter().map(|(k, v)| (k, v.into()));
        let block = BlockWire {
            properties: properties.collect(),
            ..b.block
        };
        Self {
            block: block.into(),
            place: Place {
                parent: b.place.parent,
                after: b.place.after,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LineMarkJ {
    ReadOnly,
    Copy,
    Waits {
        was: Option<Box<StoredBlockJ>>,
        left_ns: Option<u128>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewIdJ {
    pub place: EntityUri,
    pub id: EntityUri,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CauseJ {
    SecondFile { home: String },
    Emptied,
    NoPage(String),
    CannotWrite(String),
    ShareNotHere,
    LineOfAnotherPage { line: EntityUri, page: EntityUri },
    NoPath(String),
    PathTaken { by: EntityUri },
    DiskRefuses(String),
    WouldLose { line: EntityUri },
    SecondNameOfSlot { slot: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefusalJ {
    cause: CauseJ,
    saw: Option<String>,
    page: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RowJ {
    Record(String),
    OnDisk(String),
    Page(EntityUri),
    Slot(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitJ {
    row: RowJ,
    held: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwedJ {
    Rows,
    Images,
    HistoryEntry(u64),
    CommandFile,
    CommandRemoval,
}

/// The row of `file_sync`: the whole record. The `file` row beside it is a copy
/// for other readers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncRow {
    pub file: String,
    pub page: EntityUri,
    pub store: Option<String>,
    pub format: Option<String>,
    #[serde(default = "taken_text::not_known", with = "taken_text")]
    pub being_taken_in: Option<TakenText>,
    pub base: BaseJ,
    pub open_write: Option<OpenWriteJ>,
    pub lines: Vec<(EntityUri, LineMarkJ)>,
    pub new_ids: Vec<NewIdJ>,
    pub refusal: Option<RefusalJ>,
    pub waits: Vec<WaitJ>,
    pub owes: Vec<OwedJ>,
}

/// [`SyncRow::being_taken_in`]. A mark whose text cannot be read is still a
/// mark, and the rest of its row is good.
mod taken_text {
    use super::*;

    #[derive(Serialize, Deserialize)]
    enum TakenJ {
        Known(String),
        NotKnown,
    }

    pub fn not_known() -> Option<TakenText> {
        Some(TakenText::NotKnown)
    }

    pub fn serialize<S: Serializer>(taken: &Option<TakenText>, s: S) -> Result<S::Ok, S::Error> {
        taken
            .map(|t| match t {
                TakenText::Known(hash) => TakenJ::Known(hash_hex(&hash)),
                TakenText::NotKnown => TakenJ::NotKnown,
            })
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<TakenText>, D::Error> {
        let saved = serde_json::Value::deserialize(d)?;
        read(&saved).or_else(|why| {
            planted_faults::fault!(
                "holon-file-sync-ports::rec-unreadable-taken-text-damages-the-row",
                {
                    tracing::warn!(
                        "[RecordStore] the text of the mark {saved} is not known: {why}"
                    );
                    Ok(not_known())
                },
                Err(D::Error::custom(why))
            )
        })
    }

    fn read(saved: &serde_json::Value) -> Result<Option<TakenText>, Bad> {
        Ok(
            match Option::deserialize(saved).map_err(|e| e.to_string())? {
                None => None,
                Some(TakenJ::Known(hash)) => Some(TakenText::Known(parse_hash(&hash)?)),
                Some(TakenJ::NotKnown) => not_known(),
            },
        )
    }
}

/// A `file_sync` row. `Mark`: the file had no record when it was marked; a
/// load leaves the row out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SyncJ {
    Record(Box<SyncRow>),
    Mark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlotRowJ {
    pub page: EntityUri,
    pub file: String,
    pub old: BaseJ,
    pub decided: (StampJ, String),
    pub came_off: i64,
    pub changed: Option<i64>,
    pub store: Option<String>,
    /// Missing in a row of an older Holon.
    #[serde(default)]
    pub new_ids: Vec<NewIdJ>,
    pub was_page_for_ns: u128,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WhyNoFileJ {
    GoneWithNews,
    Replaced { by: EntityUri, at: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoFileJ {
    pub why: WhyNoFileJ,
    pub base: BaseJ,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StoreDocJ {
    Global,
    Layout,
    Share(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineNoteJ {
    PutBack {
        line: EntityUri,
        seen: String,
    },
    OverruledPlace {
        line: EntityUri,
    },
    OverruledLife {
        line: EntityUri,
    },
    MovedTo {
        new: EntityUri,
        old: EntityUri,
        doc: StoreDocJ,
        copied: BTreeMap<EntityUri, String>,
        source_left: bool,
        told: BTreeSet<String>,
    },
}

/// The notes file. The version before wrote a bare list of undone deletions.
pub fn parse_notes(bytes: &[u8]) -> Result<Result<Vec<LineNote>, Bad>, Bad> {
    if let Ok(old) = serde_json::from_slice::<Vec<UndoneDeletionRecord>>(bytes) {
        return Ok(old.iter().map(undone_deletion).collect());
    }
    let notes = from_json::<Vec<LineNoteJ>>(bytes)?;
    Ok(notes.and_then(|n| n.into_iter().map(LineNoteJ::parse).collect()))
}

fn undone_deletion(r: &UndoneDeletionRecord) -> Result<LineNote, Bad> {
    Ok(LineNote::PutBack {
        line: EntityUri::parse(&r.block)
            .map_err(|e| format!("block {:?} of an undone deletion: {e}", r.block))?,
        // sha256 of the parent and the rendered lines, not a TextHash of a
        // text: it equals no hash that the core makes.
        seen: parse_hash(&r.put_back)?,
    })
}

impl BaseJ {
    /// The form of `file.base_hash`: empty without a text.
    pub fn hash(&self) -> &str {
        match self {
            Self::Known { hash, .. } => hash,
            Self::None | Self::NotKnown(_) => "",
        }
    }
}

pub fn hash_hex(h: &TextHash) -> String {
    hex::encode(h.0)
}

pub fn parse_hash(s: &str) -> Result<TextHash, Bad> {
    let bytes = hex::decode(s).map_err(|e| format!("text hash {s:?}: {e}"))?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|b: Vec<u8>| format!("text hash {s:?} has {} bytes, not 32", b.len()))?;
    Ok(TextHash(bytes))
}

pub fn parse_key(s: &str) -> Result<FileKey, Bad> {
    FileKey::parse(s).map_err(|e| e.to_string())
}

/// The folder of the slots of the pages on another disk than the vault, in the
/// folder of the page. The same name as in the disk port.
pub const OTHER_DISK_SLOTS: &str = ".holon-slots";

/// The ending of the second name of a slot, where a removal can leave its
/// text. The same as in the disk port.
pub const GOING: &str = "going";

/// A slot is a file below `.holon/slots/`, below a `.holon-slots/`, or the
/// exchange file of the version before beside its page. Any other name could
/// lead the disk port out of the vault.
pub fn parse_slot(s: &str) -> Result<SlotName, Bad> {
    if planted_faults::fault!(
        "holon-file-sync-ports::rec-slot-name-not-checked",
        false,
        true
    ) {
        return Ok(SlotName(s.to_string()));
    }
    let path = Path::new(s);
    let parts: Vec<&str> = path
        .components()
        .map(|c| match c {
            Component::Normal(p) => p.to_str(),
            _ => None,
        })
        .collect::<Option<_>>()
        .ok_or_else(|| format!("the slot name {s:?} is not a plain path in the vault"))?;
    if parts.join("/") != s {
        return Err(format!(
            "the slot name {s:?} is not a plain path in the vault"
        ));
    }
    let folder = &parts[..parts.len().saturating_sub(1)];
    let in_slots = folder == [VAULT_STATE_DIR, "slots"] || folder.last() == Some(&OTHER_DISK_SLOTS);
    if in_slots || atomic_temp_target(path).is_some() {
        Ok(SlotName(s.to_string()))
    } else {
        Err(format!("the slot name {s:?} is in no slot folder"))
    }
}

impl From<&NewId> for NewIdJ {
    fn from(n: &NewId) -> Self {
        Self {
            place: n.place.clone(),
            id: n.id.clone(),
            text: hash_hex(&n.text),
        }
    }
}

impl NewIdJ {
    pub fn parse(&self) -> Result<NewId, Bad> {
        Ok(NewId {
            place: self.place.clone(),
            id: self.id.clone(),
            text: parse_hash(&self.text)?,
        })
    }
}

pub fn dur_ns(d: &Duration) -> u128 {
    d.as_nanos()
}

pub fn parse_dur(ns: u128) -> Result<Duration, Bad> {
    let secs = u64::try_from(ns / 1_000_000_000).map_err(|e| format!("duration {ns} ns: {e}"))?;
    Ok(Duration::new(secs, (ns % 1_000_000_000) as u32))
}

impl From<&Refusal> for RefusalJ {
    fn from(r: &Refusal) -> Self {
        let cause = match &r.cause {
            Cause::SecondFile { home } => CauseJ::SecondFile {
                home: home.as_str().to_string(),
            },
            Cause::Emptied => CauseJ::Emptied,
            Cause::NoPage(r) => CauseJ::NoPage(r.0.clone()),
            Cause::CannotWrite(r) => CauseJ::CannotWrite(r.0.clone()),
            Cause::ShareNotHere => CauseJ::ShareNotHere,
            Cause::LineOfAnotherPage { line, page } => CauseJ::LineOfAnotherPage {
                line: line.clone(),
                page: page.clone(),
            },
            Cause::NoPath(r) => CauseJ::NoPath(r.0.clone()),
            Cause::PathTaken { by } => CauseJ::PathTaken { by: by.clone() },
            Cause::DiskRefuses(r) => CauseJ::DiskRefuses(r.0.clone()),
            Cause::WouldLose { line } => CauseJ::WouldLose { line: line.clone() },
            Cause::SecondNameOfSlot { slot } => CauseJ::SecondNameOfSlot {
                slot: slot.0.clone(),
            },
        };
        Self {
            cause,
            saw: r.saw.as_ref().map(hash_hex),
            page: r.page.as_ref().map(hash_hex),
        }
    }
}

impl RefusalJ {
    pub fn parse(&self) -> Result<Refusal, Bad> {
        let cause = match &self.cause {
            CauseJ::SecondFile { home } => Cause::SecondFile {
                home: parse_key(home)?,
            },
            CauseJ::Emptied => Cause::Emptied,
            CauseJ::NoPage(r) => Cause::NoPage(Reason(r.clone())),
            CauseJ::CannotWrite(r) => Cause::CannotWrite(Reason(r.clone())),
            CauseJ::ShareNotHere => Cause::ShareNotHere,
            CauseJ::LineOfAnotherPage { line, page } => Cause::LineOfAnotherPage {
                line: line.clone(),
                page: page.clone(),
            },
            CauseJ::NoPath(r) => Cause::NoPath(Reason(r.clone())),
            CauseJ::PathTaken { by } => Cause::PathTaken { by: by.clone() },
            CauseJ::DiskRefuses(r) => Cause::DiskRefuses(Reason(r.clone())),
            CauseJ::WouldLose { line } => Cause::WouldLose { line: line.clone() },
            CauseJ::SecondNameOfSlot { slot } => Cause::SecondNameOfSlot {
                slot: parse_slot(slot)?,
            },
        };
        Ok(Refusal {
            cause,
            saw: self.saw.as_deref().map(parse_hash).transpose()?,
            page: self.page.as_deref().map(parse_hash).transpose()?,
        })
    }
}

impl From<&Wait> for WaitJ {
    fn from(w: &Wait) -> Self {
        let row = match &w.row {
            Row::Record(k) => RowJ::Record(k.as_str().to_string()),
            Row::OnDisk(k) => RowJ::OnDisk(k.as_str().to_string()),
            Row::Page(p) => RowJ::Page(p.clone()),
            Row::Slot(s) => RowJ::Slot(s.0.clone()),
        };
        Self {
            row,
            held: w.held.as_ref().map(hash_hex),
        }
    }
}

impl WaitJ {
    pub fn parse(&self) -> Result<Wait, Bad> {
        let row = match &self.row {
            RowJ::Record(k) => Row::Record(parse_key(k)?),
            RowJ::OnDisk(k) => Row::OnDisk(parse_key(k)?),
            RowJ::Page(p) => Row::Page(p.clone()),
            RowJ::Slot(s) => Row::Slot(parse_slot(s)?),
        };
        Ok(Wait {
            row,
            held: self.held.as_deref().map(parse_hash).transpose()?,
        })
    }
}

impl From<&Owed> for OwedJ {
    fn from(o: &Owed) -> Self {
        match o {
            Owed::Rows => Self::Rows,
            Owed::Images => Self::Images,
            Owed::HistoryEntry(n) => Self::HistoryEntry(n.0),
            Owed::Command(Wrote::File) => Self::CommandFile,
            Owed::Command(Wrote::Removal) => Self::CommandRemoval,
        }
    }
}

impl From<OwedJ> for Owed {
    fn from(o: OwedJ) -> Self {
        match o {
            OwedJ::Rows => Self::Rows,
            OwedJ::Images => Self::Images,
            OwedJ::HistoryEntry(n) => Self::HistoryEntry(ChangeNo(n)),
            OwedJ::CommandFile => Self::Command(Wrote::File),
            OwedJ::CommandRemoval => Self::Command(Wrote::Removal),
        }
    }
}

impl From<&StoreDoc> for StoreDocJ {
    fn from(d: &StoreDoc) -> Self {
        match d {
            StoreDoc::Global => Self::Global,
            StoreDoc::Layout => Self::Layout,
            StoreDoc::Share(s) => Self::Share(s.clone()),
        }
    }
}

impl From<StoreDocJ> for StoreDoc {
    fn from(d: StoreDocJ) -> Self {
        match d {
            StoreDocJ::Global => Self::Global,
            StoreDocJ::Layout => Self::Layout,
            StoreDocJ::Share(s) => Self::Share(s),
        }
    }
}

impl From<&LineNote> for LineNoteJ {
    fn from(n: &LineNote) -> Self {
        match n {
            LineNote::PutBack { line, seen } => Self::PutBack {
                line: line.clone(),
                seen: hash_hex(seen),
            },
            LineNote::Overruled {
                line,
                what: Overruled::Place,
            } => Self::OverruledPlace { line: line.clone() },
            LineNote::Overruled {
                line,
                what: Overruled::Life,
            } => Self::OverruledLife { line: line.clone() },
            LineNote::MovedTo {
                new,
                from,
                source,
                told,
            } => Self::MovedTo {
                new: new.clone(),
                old: from.old.clone(),
                doc: (&from.doc).into(),
                copied: from
                    .copied
                    .iter()
                    .map(|(l, h)| (l.clone(), hash_hex(h)))
                    .collect(),
                source_left: matches!(source, SourceLeft::Yes),
                told: told.iter().map(hash_hex).collect(),
            },
        }
    }
}

impl LineNoteJ {
    pub fn parse(self) -> Result<LineNote, Bad> {
        Ok(match self {
            Self::PutBack { line, seen } => LineNote::PutBack {
                line,
                seen: parse_hash(&seen)?,
            },
            Self::OverruledPlace { line } => LineNote::Overruled {
                line,
                what: Overruled::Place,
            },
            Self::OverruledLife { line } => LineNote::Overruled {
                line,
                what: Overruled::Life,
            },
            Self::MovedTo {
                new,
                old,
                doc,
                copied,
                source_left,
                told,
            } => LineNote::MovedTo {
                new,
                from: MovedFrom {
                    old,
                    doc: doc.into(),
                    copied: copied
                        .into_iter()
                        .map(|(l, h)| Ok((l, parse_hash(&h)?)))
                        .collect::<Result<_, Bad>>()?,
                },
                source: if source_left {
                    SourceLeft::Yes
                } else {
                    SourceLeft::NotYet
                },
                told: told
                    .iter()
                    .map(|h| parse_hash(h))
                    .collect::<Result<_, Bad>>()?,
            },
        })
    }
}
