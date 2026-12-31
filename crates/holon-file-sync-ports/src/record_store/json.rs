//! The JSON form of the rows of [`super::RECORD_TABLES`], and of the entries of
//! the notes file. A text is held by its hash; the text itself is a file in the
//! bases.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Component;
use std::path::Path;
use std::time::Duration;

use holon_api::BlockWire;
use holon_api::BlockWriteField;
use holon_api::DrawerFault;
use holon_api::EntityUri;
use holon_api::LossKind;
use holon_api::QuantityCell;
use holon_api::RemovedTag;
use holon_api::RenderLoss;
use holon_api::Value;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::file_port::WhyKept;
use holon_file_sync::record::Cause;
use holon_file_sync::record::GoneTogether;
use holon_file_sync::record::Held;
use holon_file_sync::record::Hidden;
use holon_file_sync::record::Holds;
use holon_file_sync::record::KeptRow;
use holon_file_sync::record::LineMark;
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
use holon_file_sync::types::LineId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::Stamp;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::UnreadPlace;
use holon_file_sync::types::WallTime;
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

/// For each `Option` of a row: without it serde reads a missing key as `None`.
fn there<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(d)
}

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
    Known {
        hash: String,
        #[serde(deserialize_with = "there")]
        stamp: Option<StampJ>,
    },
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
    #[serde(deserialize_with = "there")]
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
        let StoredBlock {
            block,
            place: Place { parent, after },
        } = b;
        let mut block = BlockWire::from(block);
        let properties = std::mem::take(&mut block.properties);
        Self {
            block,
            properties: properties
                .iter()
                .map(|(k, v)| (k.clone(), v.into()))
                .collect(),
            place: PlaceJ {
                parent: parent.clone(),
                after: after.clone(),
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
        #[serde(deserialize_with = "there")]
        was: Option<Box<StoredBlockJ>>,
        #[serde(deserialize_with = "there")]
        left_ns: Option<u128>,
        with_file: bool,
        #[serde(default)]
        original: Option<Box<StoredBlockJ>>,
    },
    CutCopy,
    NotOut,
}

impl From<&LineMark> for LineMarkJ {
    fn from(mark: &LineMark) -> Self {
        let block = |b: &Option<Box<StoredBlock>>| b.as_deref().map(|b| Box::new(b.into()));
        match mark {
            LineMark::ReadOnly => Self::ReadOnly,
            LineMark::Copy => Self::Copy,
            LineMark::CutCopy => planted_faults::fault!(
                "holon-file-sync-ports::rec-cut-copy-is-a-copy",
                Self::CutCopy,
                Self::Copy
            ),
            LineMark::Waits {
                was,
                left,
                with_file,
                original,
            } => Self::Waits {
                was: block(was),
                left_ns: left.as_ref().map(dur_ns),
                with_file: planted_faults::fault!(
                    "holon-file-sync-ports::rec-with-file-not-saved",
                    *with_file,
                    false
                ),
                original: planted_faults::fault!(
                    "holon-file-sync-ports::rec-original-not-saved",
                    block(original),
                    None
                ),
            },
            LineMark::NotOut => planted_faults::fault!(
                "holon-file-sync-ports::rec-not-out-not-saved",
                Self::NotOut,
                Self::Copy
            ),
        }
    }
}

impl LineMarkJ {
    fn parse(&self) -> Result<LineMark, Bad> {
        let block = |b: &Option<Box<StoredBlockJ>>| b.clone().map(|b| Box::new((*b).into()));
        Ok(match self {
            Self::ReadOnly => LineMark::ReadOnly,
            Self::Copy => LineMark::Copy,
            Self::CutCopy => LineMark::CutCopy,
            Self::NotOut => LineMark::NotOut,
            Self::Waits {
                was,
                left_ns,
                with_file,
                original,
            } => LineMark::Waits {
                was: block(was),
                left: left_ns.map(parse_dur).transpose()?,
                with_file: *with_file,
                original: block(original),
            },
        })
    }
}

pub fn marks_j(marks: &BTreeMap<LineId, LineMark>) -> Vec<(EntityUri, LineMarkJ)> {
    let marks = marks.iter();
    marks
        .map(|(line, mark)| (line.clone(), mark.into()))
        .collect()
}

pub fn parse_marks(saved: &[(EntityUri, LineMarkJ)]) -> Result<BTreeMap<LineId, LineMark>, Bad> {
    let mut marks = BTreeMap::new();
    for (line, mark) in saved {
        if marks.insert(line.clone(), mark.parse()?).is_some() {
            return Err(format!("line {line} has two marks"));
        }
    }
    Ok(marks)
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
    CutInLetter,
    CannotWrite(String),
    ShareNotHere,
    NoPath(String),
    PathTaken { by: EntityUri },
    DiskRefuses(String),
    WouldLose { line: EntityUri },
    SecondNameOfSlot { slot: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefusalJ {
    cause: CauseJ,
    #[serde(deserialize_with = "there")]
    saw: Option<String>,
    names: BTreeSet<EntityUri>,
    #[serde(deserialize_with = "there")]
    page: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RowJ {
    Record(String),
    OnDisk(String),
    Page(EntityUri),
    Slot(String),
    FreePath(String),
    NoFile(EntityUri),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum HeldJ {
    Text(String),
    Unreadable,
    Silent,
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitJ {
    row: RowJ,
    held: HeldJ,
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
    #[serde(deserialize_with = "there")]
    pub store: Option<String>,
    #[serde(deserialize_with = "there")]
    pub stored: Option<String>,
    pub paired: bool,
    #[serde(deserialize_with = "there")]
    pub format: Option<String>,
    #[serde(deserialize_with = "there")]
    pub saved: Option<StampJ>,
    /// The times as text, as in [`StampJ`].
    pub over: BTreeMap<EntityUri, String>,
    #[serde(with = "taken_text")]
    pub being_taken_in: Option<TakenText>,
    #[serde(deserialize_with = "there")]
    pub old_title: Option<String>,
    pub base: BaseJ,
    /// A row without the value is young.
    #[serde(default = "yes")]
    pub base_young: bool,
    #[serde(deserialize_with = "there")]
    pub base_file: Option<String>,
    /// A row without the value: not known.
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(deserialize_with = "there")]
    pub open_write: Option<OpenWriteJ>,
    pub lines: Vec<(EntityUri, LineMarkJ)>,
    pub new_ids: Vec<NewIdJ>,
    #[serde(deserialize_with = "there")]
    pub refusal: Option<RefusalJ>,
    pub home_unread: bool,
    pub waits: Vec<WaitJ>,
    pub owes: Vec<OwedJ>,
}

fn yes() -> bool {
    true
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

    fn not_known() -> Option<TakenText> {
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
    #[serde(deserialize_with = "there")]
    pub changed: Option<i64>,
    pub back: BTreeSet<EntityUri>,
    pub pasted: BTreeSet<EntityUri>,
    pub copies: BTreeSet<EntityUri>,
    pub holds: HoldsJ,
    #[serde(deserialize_with = "there")]
    pub read: Option<(StampJ, String)>,
    #[serde(deserialize_with = "there")]
    pub store: Option<String>,
    pub new_ids: Vec<NewIdJ>,
    pub was_page_for_ns: u128,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HoldsJ {
    Own,
    Other(EntityUri),
    NotKnown,
}

impl From<&Holds> for HoldsJ {
    fn from(holds: &Holds) -> Self {
        match holds {
            Holds::Own => Self::Own,
            Holds::Other(page) => Self::Other(page.clone()),
            Holds::NotKnown => Self::NotKnown,
        }
    }
}

impl From<HoldsJ> for Holds {
    fn from(holds: HoldsJ) -> Self {
        match holds {
            HoldsJ::Own => Self::Own,
            HoldsJ::Other(page) => Self::Other(page),
            HoldsJ::NotKnown => Self::NotKnown,
        }
    }
}

/// The one row of `file_gone_together`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoneTogetherJ {
    pages: BTreeMap<EntityUri, String>,
    none_left: bool,
}

impl From<&GoneTogether> for GoneTogetherJ {
    fn from(gone: &GoneTogether) -> Self {
        let GoneTogether { pages, none_left } = gone;
        let pages = pages.iter();
        Self {
            pages: pages
                .map(|(page, file)| (page.clone(), file.as_str().to_string()))
                .collect(),
            none_left: *none_left,
        }
    }
}

impl GoneTogetherJ {
    pub fn parse(self) -> Result<GoneTogether, Bad> {
        let Self { pages, none_left } = self;
        let pages = pages.into_iter();
        Ok(GoneTogether {
            pages: pages
                .map(|(page, file)| Ok((page, parse_key(&file)?)))
                .collect::<Result<_, Bad>>()?,
            none_left,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WhyNoFileJ {
    GoneWithNews,
    Replaced { by: EntityUri, at: String },
    Going { at: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NoFileJ {
    pub why: WhyNoFileJ,
    pub base: BaseJ,
    pub base_file: String,
    pub lines: Vec<(EntityUri, LineMarkJ)>,
    #[serde(deserialize_with = "there")]
    pub store: Option<String>,
    #[serde(deserialize_with = "there")]
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HiddenJ {
    fields: Vec<(String, ValueJ)>,
    moved_off: Vec<StoredBlockJ>,
    back: bool,
    at: i64,
}

impl HiddenJ {
    /// The line and its row.
    pub fn of(hidden: &Hidden) -> (&LineId, Self) {
        let Hidden {
            line,
            fields,
            moved_off,
            back,
            at,
        } = hidden;
        let fields = fields
            .iter()
            .map(|(f, v)| (f.as_str().to_string(), v.into()));
        let row = Self {
            fields: planted_faults::fault!(
                "holon-file-sync-ports::rec-hidden-fields-not-saved",
                fields.collect(),
                Vec::new()
            ),
            moved_off: planted_faults::fault!(
                "holon-file-sync-ports::rec-hidden-moved-off-not-saved",
                moved_off.iter().map(StoredBlockJ::from).collect(),
                Vec::new()
            ),
            back: planted_faults::fault!(
                "holon-file-sync-ports::rec-hidden-back-not-saved",
                *back,
                false
            ),
            at: at.0,
        };
        (line, row)
    }

    pub fn parse(self, line: LineId) -> Result<Hidden, Bad> {
        let Self {
            fields,
            moved_off,
            back,
            at,
        } = self;
        let fields = fields.into_iter().map(|(f, v)| {
            let field = BlockWriteField::parse(&f).map_err(|e| e.to_string())?;
            Ok((field, v.into()))
        });
        Ok(Hidden {
            line,
            fields: fields.collect::<Result<_, Bad>>()?,
            moved_off: moved_off.into_iter().map(StoredBlock::from).collect(),
            back,
            at: WallTime(at),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct LossJ {
    block: EntityUri,
    field: String,
    value: String,
    #[serde(with = "LossKindJ")]
    kind: LossKind,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "LossKind")]
enum LossKindJ {
    NoHeadlineDrawerKey,
    NoFileDrawerKey,
    NoHeaderArgKey,
    Unreadable,
    NoReading,
    NotText,
    NoPlace,
    OtherValueInFile(String),
    IdInUnreadDrawer(#[serde(with = "DrawerFaultJ")] DrawerFault),
    IdInBody,
    IdMovedFromBody,
    SeveralIdLines(Vec<String>),
    IdLineRemoved,
    DrawerStaysAsText(#[serde(with = "DrawerFaultJ")] DrawerFault),
    NoKeywordLine,
    WrittenBeforeSource,
    WrittenAfterSource,
    UndeclaredTaskState(Vec<String>),
    MixedLineBreaks,
    ReadsBackAs(String),
    IdAdded,
    OldTitleLineRemoved(String),
    TitleLineRemoved,
    TaskKeywordLineRemoved,
    Refused(String),
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "DrawerFault")]
enum DrawerFaultJ {
    BlankLineBefore,
    BlankLineInside,
    NoPropertyLine(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum UnreadPlaceJ {
    File(String),
    Folder(String),
    LockFile(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum WhyKeptJ {
    SameWord,
    BothStand,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeptJ {
    lost: Vec<LossJ>,
    #[serde(deserialize_with = "there")]
    may_be_in: Option<(EntityUri, UnreadPlaceJ)>,
    #[serde(deserialize_with = "there")]
    why: Option<(EntityUri, WhyKeptJ)>,
    /// The line of `SameWord`. A row without the value: not known.
    #[serde(default)]
    line: Option<EntityUri>,
    saved: i64,
    dismissed: bool,
}

impl KeptJ {
    /// The copy and its row.
    pub fn of(kept: &KeptRow) -> (&FileKey, Self) {
        let KeptRow {
            at,
            lost,
            may_be_in,
            why,
            saved,
            dismissed,
        } = kept;
        let may_be_in = may_be_in.as_ref().map(|(page, place)| {
            let place = match place {
                UnreadPlace::File(file) => UnreadPlaceJ::File(file.as_str().to_string()),
                UnreadPlace::Folder(folder) => UnreadPlaceJ::Folder(folder.clone()),
                UnreadPlace::LockFile(lock) => UnreadPlaceJ::LockFile(lock.clone()),
            };
            (page.clone(), place)
        });
        let lost = lost.iter().map(|loss| {
            let RenderLoss {
                block,
                field,
                value,
                kind,
            } = loss.clone();
            LossJ {
                block,
                field,
                value,
                kind,
            }
        });
        (
            at,
            Self {
                lost: planted_faults::fault!(
                    "holon-file-sync-ports::rec-kept-losses-not-saved",
                    lost.collect(),
                    Vec::new()
                ),
                may_be_in: planted_faults::fault!(
                    "holon-file-sync-ports::rec-kept-place-not-saved",
                    may_be_in,
                    None
                ),
                why: planted_faults::fault!(
                    "holon-file-sync-ports::rec-kept-reason-not-saved",
                    (why.as_ref()).map(|(page, why)| (
                        page.clone(),
                        match why {
                            WhyKept::SameWord(_) => WhyKeptJ::SameWord,
                            WhyKept::BothStand => WhyKeptJ::BothStand,
                        }
                    )),
                    None
                ),
                line: planted_faults::fault!(
                    "holon-file-sync-ports::rec-kept-line-not-saved",
                    match why {
                        Some((_, WhyKept::SameWord(line))) => line.clone(),
                        Some((_, WhyKept::BothStand)) | None => None,
                    },
                    None
                ),
                saved: saved.0,
                dismissed: planted_faults::fault!(
                    "holon-file-sync-ports::rec-kept-dismissed-not-saved",
                    *dismissed,
                    false
                ),
            },
        )
    }

    pub fn parse(self, at: FileKey) -> Result<KeptRow, Bad> {
        let Self {
            lost,
            may_be_in,
            why,
            line,
            saved,
            dismissed,
        } = self;
        let place = |place| {
            Ok::<_, Bad>(match place {
                UnreadPlaceJ::File(file) => UnreadPlace::File(parse_key(&file)?),
                UnreadPlaceJ::Folder(folder) => UnreadPlace::Folder(folder),
                UnreadPlaceJ::LockFile(lock) => UnreadPlace::LockFile(lock),
            })
        };
        let lost = lost.into_iter().map(|loss| {
            let LossJ {
                block,
                field,
                value,
                kind,
            } = loss;
            RenderLoss {
                block,
                field,
                value,
                kind,
            }
        });
        Ok(KeptRow {
            at,
            lost: lost.collect(),
            may_be_in: may_be_in
                .map(|(page, at)| Ok::<_, Bad>((page, place(at)?)))
                .transpose()?,
            why: match (why, line) {
                (Some((page, WhyKeptJ::SameWord)), line) => Some((page, WhyKept::SameWord(line))),
                (Some((page, WhyKeptJ::BothStand)), None) => Some((page, WhyKept::BothStand)),
                (None, None) => None,
                (_, Some(line)) => {
                    return Err(format!("the copy names the line {line} without a reason"));
                }
            },
            saved: WallTime(saved),
            dismissed,
        })
    }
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
    OverruledOldText {
        line: EntityUri,
    },
    OldTitle {
        page: EntityUri,
        title: String,
    },
    Lacking {
        page: EntityUri,
        #[serde(deserialize_with = "there")]
        by: Option<String>,
        lines: BTreeSet<EntityUri>,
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
        let NewId { place, id, text } = n;
        Self {
            place: place.clone(),
            id: id.clone(),
            text: hash_hex(text),
        }
    }
}

impl NewIdJ {
    pub fn parse(&self) -> Result<NewId, Bad> {
        let Self { place, id, text } = self;
        Ok(NewId {
            place: place.clone(),
            id: id.clone(),
            text: parse_hash(text)?,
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
        let Refusal {
            cause,
            saw,
            names,
            page,
        } = r;
        let cause = match cause {
            Cause::SecondFile { home } => CauseJ::SecondFile {
                home: home.as_str().to_string(),
            },
            Cause::Emptied => CauseJ::Emptied,
            Cause::NoPage(r) => CauseJ::NoPage(r.0.clone()),
            Cause::CutInLetter => CauseJ::CutInLetter,
            Cause::CannotWrite(r) => CauseJ::CannotWrite(r.0.clone()),
            Cause::ShareNotHere => CauseJ::ShareNotHere,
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
            saw: saw.as_ref().map(hash_hex),
            names: planted_faults::fault!(
                "holon-file-sync-ports::rec-refusal-names-not-saved",
                names.clone(),
                BTreeSet::new()
            ),
            page: page.as_ref().map(hash_hex),
        }
    }
}

impl RefusalJ {
    pub fn parse(&self) -> Result<Refusal, Bad> {
        let Self {
            cause,
            saw,
            names,
            page,
        } = self;
        let cause = match cause {
            CauseJ::SecondFile { home } => Cause::SecondFile {
                home: parse_key(home)?,
            },
            CauseJ::Emptied => Cause::Emptied,
            CauseJ::NoPage(r) => Cause::NoPage(Reason(r.clone())),
            CauseJ::CutInLetter => Cause::CutInLetter,
            CauseJ::CannotWrite(r) => Cause::CannotWrite(Reason(r.clone())),
            CauseJ::ShareNotHere => Cause::ShareNotHere,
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
            saw: saw.as_deref().map(parse_hash).transpose()?,
            names: names.clone(),
            page: page.as_deref().map(parse_hash).transpose()?,
        })
    }
}

impl From<&Wait> for WaitJ {
    fn from(w: &Wait) -> Self {
        let Wait { row, held } = w;
        let row = match row {
            Row::Record(k) => RowJ::Record(k.as_str().to_string()),
            Row::OnDisk(k) => RowJ::OnDisk(k.as_str().to_string()),
            Row::Page(p) => RowJ::Page(p.clone()),
            Row::Slot(s) => RowJ::Slot(s.0.clone()),
            Row::FreePath(k) => RowJ::FreePath(k.as_str().to_string()),
            Row::NoFile(p) => RowJ::NoFile(p.clone()),
        };
        let held = match held {
            Held::Text(hash) => HeldJ::Text(hash_hex(hash)),
            Held::Unreadable => planted_faults::fault!(
                "holon-file-sync-ports::rec-held-unreadable-is-nothing",
                HeldJ::Unreadable,
                HeldJ::Nothing
            ),
            Held::Silent => HeldJ::Silent,
            Held::Nothing => HeldJ::Nothing,
        };
        Self { row, held }
    }
}

impl WaitJ {
    pub fn parse(&self) -> Result<Wait, Bad> {
        let Self { row, held } = self;
        let row = match row {
            RowJ::Record(k) => Row::Record(parse_key(k)?),
            RowJ::OnDisk(k) => Row::OnDisk(parse_key(k)?),
            RowJ::Page(p) => Row::Page(p.clone()),
            RowJ::Slot(s) => Row::Slot(parse_slot(s)?),
            RowJ::FreePath(k) => Row::FreePath(parse_key(k)?),
            RowJ::NoFile(p) => Row::NoFile(p.clone()),
        };
        let held = match held {
            HeldJ::Text(hash) => Held::Text(parse_hash(hash)?),
            HeldJ::Unreadable => Held::Unreadable,
            HeldJ::Silent => Held::Silent,
            HeldJ::Nothing => Held::Nothing,
        };
        Ok(Wait { row, held })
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
            LineNote::Overruled {
                line,
                what: Overruled::OldText,
            } => Self::OverruledOldText { line: line.clone() },
            LineNote::OldTitle { page, title } => Self::OldTitle {
                page: page.clone(),
                title: title.clone(),
            },
            LineNote::Lacking { page, by, lines } => Self::Lacking {
                page: page.clone(),
                by: planted_faults::fault!(
                    "holon-file-sync-ports::rec-lacking-note-forgets-its-slot",
                    by.as_ref().map(|slot| slot.0.clone()),
                    None
                ),
                lines: lines.clone(),
            },
            LineNote::MovedTo {
                new,
                from: MovedFrom { old, doc, copied },
                source,
                told,
            } => Self::MovedTo {
                new: new.clone(),
                old: old.clone(),
                doc: doc.into(),
                copied: copied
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
            Self::OverruledOldText { line } => LineNote::Overruled {
                line,
                what: Overruled::OldText,
            },
            Self::OldTitle { page, title } => LineNote::OldTitle { page, title },
            Self::Lacking { page, by, lines } => LineNote::Lacking {
                page,
                by: by.as_deref().map(parse_slot).transpose()?,
                lines,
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
