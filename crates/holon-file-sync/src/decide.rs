//! What one job does. Everything here is pure: the same facts give the same
//! decision, whatever the order of their lists.

use std::cell::LazyCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_api::BlockWriteField;

use crate::file_port::DiskSeen;
use crate::file_port::Failure;
use crate::file_port::FileChange;
use crate::file_port::FileEnd;
use crate::file_port::KeptCopy;
use crate::file_port::SlotName;
use crate::format::Format;
use crate::format::Merge;
use crate::format::Parsed;
use crate::job::CUT_IN_LETTER;
use crate::lines;
use crate::notice::Answer;
use crate::notice::Choice;
use crate::notice::Versions;
use crate::record::Base;
use crate::record::Cause;
use crate::record::FileRecord;
use crate::record::LineMark;
use crate::record::LineNote;
use crate::record::NewId;
use crate::record::NoFile;
use crate::record::OpenWrite;
use crate::record::Owed;
use crate::record::RecordChange;
use crate::record::Refusal;
use crate::record::SlotRow;
use crate::record::TakenText;
use crate::record::Wait;
use crate::store_port::Applied;
use crate::store_port::BlockWrite;
use crate::store_port::EndNotKnown;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::PageView;
use crate::store_port::Place;
use crate::store_port::StoreChange;
use crate::store_port::StoreDoc;
use crate::store_port::StoreView;
use crate::store_port::StoredBlock;
use crate::store_port::WantedLine;
use crate::store_port::Wants;
use crate::types::ChangeNo;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Phase;
use crate::types::Reason;
use crate::types::Shown;
use crate::types::Stamp;
use crate::types::TextHash;
use crate::types::WallTime;

/// The net runs one job at a time, so a job sees no half of another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// A file whose text is not the one of its record, or with an open write.
    TakeIn(FileKey),
    /// A text that came off a page and was not the expected one.
    TakeSlot(SlotName),
    /// The store moved on: write the page, or remove the file of a page that
    /// left the store.
    WriteOut(PageId),
    /// The file of the page is gone, with proof.
    PageLost(PageId),
    Answer(Asked, Answer),
}

/// What a question of the user is about.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Asked {
    File(FileKey),
    /// A page without a file.
    Page(PageId),
}

/// All that a decision can use. The store view is read after the disk.
pub struct Facts<'a> {
    /// The page; for [`Job::TakeSlot`] the text in the slot.
    pub disk: &'a DiskSeen,
    /// Only for [`Job::TakeSlot`].
    pub slot: Option<&'a SlotRow>,
    /// The other slots of the page.
    pub slots: &'a [SlotRow],
    /// The record from before the job: without the mark "is being taken in"
    /// that the job saved for itself, which can name a text that never reached
    /// the store. For the [`conclude`] of a write: the record with the open
    /// write.
    pub record: Option<&'a FileRecord>,
    pub no_file: Option<&'a NoFile>,
    /// For the [`conclude`] of a take-in that changed the store: a view read
    /// after [`Applied::Done`]; only its version is used there.
    pub view: &'a StoreView,
    pub others: &'a BTreeMap<FileKey, Other>,
    pub notes: &'a [LineNote],
    pub phase: Phase,
    /// See [`crate::job::Given`].
    pub cut_before: Option<(Stamp, TextHash)>,
    pub took_off: TookOff,
    pub format: &'a dyn Format,
    pub merge: &'a dyn Merge,
}

/// The exchange of the open write took the text from before it off the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TookOff {
    /// An old text in the page is then the save of an old buffer.
    Yes,
    /// Also when the page is still the file from before the write, or shows
    /// the whole new text: nobody asks then.
    No,
    NotKnown,
}

/// Another file that names a page or a line of this job. The job read it
/// before its last look at its own file, so both held their text at one moment.
#[derive(Debug, Clone, PartialEq)]
pub struct Other {
    pub record: Option<Arc<FileRecord>>,
    pub now: DiskSeen,
}

/// What must be read before the job can be decided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Needs {
    pub store: Wants,
    pub files: BTreeSet<FileKey>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// The facts name a page, a line or a file that is not in them yet.
    More(Needs),
    Plan(Box<Plan>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Saved before the act. If one cannot be saved, the act does not run.
    pub copies: Vec<KeptCopy>,
    pub act: Act,
    /// The new record, if the act ends as planned.
    pub marks: Marks,
    /// All notes, over all files, after the job.
    pub notes: Vec<LineNote>,
}

/// Never the store and a file in one plan.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Nothing,
    Store(StoreChange),
    File(FileChange),
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Marks {
    pub lines: BTreeMap<LineId, LineMark>,
    pub new_ids: Vec<NewId>,
    pub refusal: Option<Refusal>,
    pub waits: Vec<Wait>,
    pub owes: BTreeSet<Owed>,
    /// The base of the new record (for [`Job::TakeSlot`] the new old text of
    /// the slot). `None`: the job keeps the base and the row of the slot.
    pub base: Option<Base>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ActEnd {
    Nothing,
    Store(Result<Applied, EndNotKnown>),
    File(FileEnd),
}

/// What a job leaves for the net.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct After {
    pub changes: Vec<RecordChange>,
    /// The last store change that `changes` tell about. They are saved after
    /// it.
    pub store: Option<(StoreDoc, ChangeNo)>,
    /// The texts that the job read itself.
    pub seen: Vec<(FileKey, DiskSeen)>,
}

/// What the job must see before the first [`decide`].
pub fn wants(
    job: &Job,
    disk: &DiskSeen,
    slot: Option<&SlotRow>,
    record: Option<&FileRecord>,
    format: &dyn Format,
) -> Needs {
    let (file, page) = match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => (file.clone(), None),
        Job::TakeSlot(_) => match record {
            Some(r) => (r.file.clone(), None),
            None => todo!("r2: a slot whose file has no record"),
        },
        Job::WriteOut(page) => match record {
            Some(r) => (r.file.clone(), Some(page.clone())),
            None => {
                return Needs {
                    store: Wants {
                        pages: vec![page.clone()],
                        lines: Vec::new(),
                        known: None,
                    },
                    files: BTreeSet::new(),
                };
            }
        },
        Job::PageLost(_) => todo!("r2: a page that lost its file"),
        Job::Answer(Asked::Page(_), _) => todo!("r2: an answer about a page without a file"),
    };
    // A text that does not parse names no line; the job refuses it.
    let parsed = page
        .is_none()
        .then(|| shown(disk).and_then(|s| parse_shown(&file, &s.text, record, format).ok()))
        .flatten();
    let page = page.unwrap_or_else(|| page_for(&file, record, parsed.as_ref()));
    let base = base_ids(&file, &page, record, Vec::new, None, format)
        .unwrap_or_default()
        .blocks;
    let mut lines: BTreeMap<LineId, bool> = base
        .iter()
        .skip(1)
        .map(|b| (b.block.id.clone(), true))
        .collect();
    // The text of an open write was made from the version of the record, the
    // one of a slot was not.
    let written = record
        .and_then(|r| r.open_write.as_ref())
        .filter(|_| !matches!(job, Job::TakeSlot(_)))
        .and_then(|write| format.parse(&file, &new_text(write)).ok());
    let written = planted_faults::fault!(
        "holon-file-sync::a-line-that-only-an-open-write-has-is-not-known-to-the-record",
        written,
        None
    );
    if let Some(written) = written {
        let lines_of_holon = written.blocks.iter().skip(1).map(|b| &b.block.id);
        let with_id = lines_of_holon.filter(|id| !written.without_id.contains(*id));
        lines.extend(with_id.map(|id| (id.clone(), true)));
    }
    if let Some(parsed) = &parsed {
        let known = lines::Known {
            text: &base,
            text_without_id: record.map_or(&[], |r| &r.new_ids),
            ..Default::default()
        };
        for b in lines::with_ids(&file, &page, parsed, &known, true, None)
            .blocks
            .into_iter()
            .skip(1)
        {
            lines.entry(b.block.id).or_insert(false);
        }
    }
    Needs {
        store: Wants {
            pages: vec![page],
            lines: lines
                .into_iter()
                .map(|(line, in_base)| WantedLine { line, in_base })
                .collect(),
            known: planted_faults::fault!(
                "holon-file-sync::the-text-of-a-slot-is-asked-for-with-the-version-of-the-page",
                slot.and_then(|s| s.store.clone()),
                None
            )
            .or_else(|| record.and_then(|r| r.store.clone())),
        },
        files: BTreeSet::new(),
    }
}

pub fn decide(job: &Job, facts: &Facts<'_>) -> Decision {
    let mut needs = wants(job, facts.disk, facts.slot, facts.record, facts.format);
    let asked: BTreeSet<LineId> = needs.store.lines.iter().map(|l| l.line.clone()).collect();
    for line in new_line_asks(job, facts) {
        if !asked.contains(&line) {
            needs.store.lines.push(WantedLine {
                line,
                in_base: false,
            });
        }
    }
    if facts.view.pages.is_empty()
        || needs
            .store
            .lines
            .iter()
            .any(|l| !facts.view.lines.contains_key(&l.line))
    {
        return Decision::More(needs);
    }
    Decision::Plan(Box::new(match job {
        Job::Answer(Asked::File(file), answer) if answer_is_late(answer, facts) => {
            asked_again(file, facts)
        }
        Job::WriteOut(_) => write_plan(&write_case(facts), facts),
        Job::Answer(Asked::File(_), answer) if rewrites(answer) => {
            write_plan(&rewrite_case(answer, facts), facts)
        }
        _ => take_plan(job, facts),
    }))
}

/// The only place that makes a new record.
pub fn conclude(job: &Job, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    let after = conclude_job(job, plan, end, facts);
    let store = planted_faults::fault!(
        "holon-file-sync::a-record-names-a-version-of-the-store-that-is-not-on-the-disk",
        store_of_version(&after, facts).or(after.store),
        after.store
    );
    After { store, ..after }
}

/// The store change that must be on the disk before a record or a slot row of
/// `after` names the version of the view: else a crash makes the store look
/// older at the next start. `None`: no record names it for the first time.
fn store_of_version(after: &After, facts: &Facts<'_>) -> Option<(StoreDoc, ChangeNo)> {
    let version = Some(&facts.view.version);
    let names_it = after.changes.iter().any(|c| match c {
        RecordChange::Record(r) => r.store.as_ref() == version,
        RecordChange::Slot(s) => s.store.as_ref() == version,
        _ => false,
    });
    let named = [
        facts.record.and_then(|r| r.store.as_ref()),
        facts.slot.and_then(|s| s.store.as_ref()),
    ];
    if !names_it || named.contains(&version) {
        return None;
    }
    let doc = match (&after.store, store_page(facts.view)) {
        (Some((doc, _)), _) | (None, StorePage::Here { doc, .. }) => doc,
        _ => &StoreDoc::Global,
    };
    let held = facts.view.holds.iter().find(|(d, _)| d == doc);
    let (_, held) = held.expect("the view names each document of its version");
    let landed = after.store.as_ref().map_or(*held, |(_, no)| *no);
    Some((doc.clone(), landed.max(*held)))
}

fn conclude_job(job: &Job, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    match job {
        // Also a late answer, which the change of the store makes no late one.
        _ if matches!(plan.act, Act::Store(_)) => conclude_take(job, plan, end, facts),
        // Without an act the facts are the ones of `decide`.
        Job::Answer(_, answer) if plan.act == Act::Nothing && answer_is_late(answer, facts) => {
            conclude_take(job, plan, end, facts)
        }
        Job::WriteOut(_) => conclude_write(&write_case(facts), plan, end, facts),
        Job::Answer(Asked::File(_), answer) if rewrites(answer) => {
            conclude_write(&rewrite_case(answer, facts), plan, end, facts)
        }
        _ => conclude_take(job, plan, end, facts),
    }
}

fn rewrites(answer: &Answer) -> bool {
    matches!(
        answer.choice,
        Choice::RewriteFromStore | Choice::DiscardFileEdit
    )
}

/// The lines of the base of the record, with the ids that they had: those of
/// the record, then those of the page of the store. Empty without a known base.
/// `lines`: as `store` of [`lines::with_ids`]; `None` leaves the id of its
/// place to a line that is in neither of the two.
fn base_ids(
    file: &FileKey,
    page: &PageId,
    record: Option<&FileRecord>,
    store: impl FnOnce() -> Vec<StoredBlock>,
    lines: Option<&BTreeMap<LineId, LineNow>>,
    format: &dyn Format,
) -> Result<lines::WithIds, Reason> {
    let Some((r, text)) = record.and_then(|r| Some((r, known_text(&r.base)?))) else {
        return Ok(lines::WithIds::default());
    };
    let parsed = format.parse(file, &text)?;
    let store = planted_faults::fault!(
        "holon-file-sync::a-last-sync-without-ids-has-the-ids-of-the-parser",
        if parsed.without_id.is_empty() {
            Vec::new()
        } else {
            store()
        },
        Vec::new()
    );
    let known = lines::Known {
        given: &r.new_ids,
        store: &store,
        ..Default::default()
    };
    Ok(lines::with_ids(
        file,
        page,
        &parsed,
        &known,
        lines.is_some(),
        lines,
    ))
}

/// [`base_ids`] for a take-in.
fn base_now(file: &FileKey, page: &PageId, facts: &Facts<'_>) -> Result<lines::WithIds, Reason> {
    let store = || shown_page(facts, file, page);
    base_ids(
        file,
        page,
        facts.record,
        store,
        Some(&facts.view.lines),
        facts.format,
    )
}

/// The page of the store as its file would show it, or as it is when no file
/// can show it.
fn shown_page(facts: &Facts<'_>, file: &FileKey, page: &PageId) -> Vec<StoredBlock> {
    match facts.view.pages.first() {
        Some(PageView::Loaded { blocks, .. }) => {
            shown_blocks(facts.format, file, page, blocks).unwrap_or_else(|_| blocks.clone())
        }
        _ => Vec::new(),
    }
}

/// The lines of another text of the file, with the ids that `known` has.
fn old_blocks(
    file: &FileKey,
    page: &PageId,
    parsed: &Parsed,
    known: &[StoredBlock],
) -> Vec<StoredBlock> {
    let known = lines::Known {
        text: known,
        ..Default::default()
    };
    lines::with_ids(file, page, parsed, &known, false, None).blocks
}

/// The text of a take-in with the ids of its lines, new ones checked against
/// the store, and the text that it is compared with, with the ids that this
/// text does not hold. For a slot it is the old text, which can be from before
/// the ids were written into the page.
fn ids_now(
    job: &Job,
    file: &FileKey,
    parsed: &Parsed,
    facts: &Facts<'_>,
) -> (lines::WithIds, Vec<StoredBlock>, Vec<NewId>) {
    let page = page_for(file, facts.record, Some(parsed));
    let base = base_now(file, &page, facts).unwrap_or_default();
    let store = LazyCell::new(|| shown_page(facts, file, &page));
    let with_ids =
        |parsed: &Parsed, given: &[NewId], text: &[StoredBlock], text_without_id: &[NewId]| {
            let store = if parsed.without_id.is_empty() {
                &[][..]
            } else {
                &store
            };
            let known = lines::Known {
                given,
                text,
                text_without_id,
                store,
            };
            lines::with_ids(file, &page, parsed, &known, true, Some(&facts.view.lines))
        };
    if let Job::TakeSlot(_) = job
        && let Some(slot) = facts.slot
        && let Some(old) = known_text(&slot.old)
        && let Ok(old) = facts.format.parse(file, &old)
    {
        let given = planted_faults::fault!(
            "holon-file-sync::the-old-text-of-a-slot-has-the-ids-of-the-page",
            &slot.new_ids[..],
            &[]
        );
        let old = with_ids(&old, given, &base.blocks, &base.new_ids);
        let mut now = with_ids(parsed, &[], &old.blocks, &old.new_ids);
        now.asked.extend(old.asked);
        now.asked.extend(base.asked);
        now.taken.extend(old.taken);
        return (now, old.blocks, old.new_ids);
    }
    let mut now = with_ids(parsed, &[], &base.blocks, &base.new_ids);
    now.asked.extend(base.asked);
    (now, base.blocks, base.new_ids)
}

/// The ids that the new lines of a take-in were checked against.
fn new_line_asks(job: &Job, facts: &Facts<'_>) -> Vec<LineId> {
    let file = match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => file.clone(),
        Job::TakeSlot(_) => facts.slot.expect("a slot job has its slot").file.clone(),
        _ => return Vec::new(),
    };
    match shown(facts.disk).map(|s| parse_shown(&file, &s.text, facts.record, facts.format)) {
        Some(Ok(parsed)) => ids_now(job, &file, &parsed, facts).0.asked,
        _ => Vec::new(),
    }
}

pub(crate) fn shown(disk: &DiskSeen) -> Option<&Shown> {
    match disk {
        DiskSeen::Text(s) | DiskSeen::CutInLetter(s) => Some(s),
        _ => None,
    }
}

fn page_for(file: &FileKey, record: Option<&FileRecord>, parsed: Option<&Parsed>) -> PageId {
    match (record, parsed.and_then(|p| p.page.clone())) {
        // A record without a base and an open write only remembers a refusal;
        // its page was made from the path and is no fact.
        (Some(r), Some(named)) if matches!(r.base, Base::None) && r.open_write.is_none() => named,
        (Some(r), Some(named)) if named != r.page => {
            todo!("r2: the file names another page than its record")
        }
        (Some(r), _) => r.page.clone(),
        (None, Some(named)) => named,
        (None, None) => lines::page_of_file(file),
    }
}

fn nothing(facts: &Facts<'_>) -> Plan {
    Plan {
        copies: Vec::new(),
        act: Act::Nothing,
        marks: facts.record.map(marks_of).unwrap_or_default(),
        notes: facts.notes.to_vec(),
    }
}

fn marks_of(record: &FileRecord) -> Marks {
    Marks {
        lines: record.lines.clone(),
        new_ids: record.new_ids.clone(),
        refusal: record.refusal.clone(),
        waits: record.waits.clone(),
        owes: record.owes.clone(),
        base: None,
    }
}

/// The page in the store, or `None` when it is not there.
enum StorePage<'a> {
    Here {
        doc: &'a StoreDoc,
        above: &'a [holon_api::block::Block],
        blocks: &'a [StoredBlock],
        below: &'a [PageBelow],
    },
    Absent,
    NotNow,
}

fn store_page(view: &StoreView) -> StorePage<'_> {
    match view.pages.first().expect("the job asked for its page") {
        PageView::Loaded {
            doc,
            above,
            blocks,
            below,
            ..
        } => StorePage::Here {
            doc,
            above,
            blocks,
            below,
        },
        PageView::Absent => StorePage::Absent,
        PageView::Damaged { .. } => planted_faults::fault!(
            "holon-file-sync::a-damaged-page-counts-as-absent",
            StorePage::NotNow,
            StorePage::Absent
        ),
        PageView::NotLoaded | PageView::OrderNotKnown => StorePage::NotNow,
    }
}

fn render(format: &dyn Format, file: &FileKey, blocks: &[StoredBlock]) -> Result<Arc<str>, Reason> {
    format.render(file, blocks).map(|r| r.text.into())
}

fn page_hash(facts: &Facts<'_>, file: &FileKey) -> Option<TextHash> {
    match store_page(facts.view) {
        // A page that cannot be rendered is told apart by the reason.
        StorePage::Here { blocks, .. } => Some(match render(facts.format, file, blocks) {
            Ok(text) => TextHash::of(&text),
            Err(reason) => TextHash::of(&reason.0),
        }),
        _ => None,
    }
}

/// The state of the page that a refused text is about. `None` also when only
/// the path gave the page its id.
fn refused_page(facts: &Facts<'_>, file: &FileKey) -> Option<TextHash> {
    let parsed = shown(facts.disk).and_then(|s| facts.format.parse(file, &s.text).ok());
    // The name of the page can be in the part that a cut text lacks.
    let whole = !matches!(facts.disk, DiskSeen::CutInLetter(_));
    let known = parsed.is_some_and(|p| p.page.is_some() || whole)
        || facts.record.is_some_and(|r| {
            !matches!(r.base, Base::None)
                || r.open_write.is_some()
                || r.refusal.as_ref().is_some_and(|r| r.page.is_some())
        });
    known.then(|| page_hash(facts, file)).flatten()
}

/// The user answered about other texts than those of now, and the question is
/// gone: the record has another refusal or one without a text, the file is
/// gone, or the page changed. Another text of a file whose refusal stands
/// waits for its take-in. `false` while one of the two texts cannot be read.
pub(crate) fn answer_is_late(answer: &Answer, facts: &Facts<'_>) -> bool {
    let asked = facts.record.is_some_and(|r| {
        r.refusal
            .as_ref()
            .is_some_and(|r| r.saw.is_some() && r.saw == answer.saw.file)
            && page_hash(facts, &r.file) == answer.saw.page
    });
    !matches!(store_page(facts.view), StorePage::NotNow)
        && !matches!(
            facts.disk,
            DiskSeen::Unreadable(_) | DiskSeen::FolderNotPresent
        )
        && answer_case(answer, facts).is_none()
        && planted_faults::fault!(
            "holon-file-sync::an-answer-during-a-save-of-the-file-goes",
            !asked || matches!(facts.disk, DiskSeen::Gone(_)),
            true
        )
}

/// The refused text is decided again on the page of now, which can take it. If
/// it does not, the question stands again. Another text of the file is decided
/// by a take-in.
fn asked_again(file: &FileKey, facts: &Facts<'_>) -> Plan {
    let saw = facts.record.and_then(|r| r.refusal.as_ref()?.saw);
    if saw.is_none() || saw != shown(facts.disk).map(|s| TextHash::of(&s.text)) {
        return nothing(facts);
    }
    let mut plan = planted_faults::fault!(
        "holon-file-sync::a-late-answer-leaves-the-refusal-without-a-new-decision",
        take_plan(&Job::TakeIn(file.clone()), facts),
        nothing(facts)
    );
    if let Some(refusal) = &mut plan.marks.refusal {
        refusal.page = refused_page(facts, file);
    }
    plan
}

/// The page in the store has a line of the last sync. `true` also while the
/// store does not show the page.
fn holds_base_lines(file: &FileKey, facts: &Facts<'_>) -> bool {
    let StorePage::Here { blocks, .. } = store_page(facts.view) else {
        return true;
    };
    let page = &blocks[0].block.id;
    // A base that does not parse names no line that could be asked about.
    let base = base_now(file, page, facts).unwrap_or_default().blocks;
    planted_faults::fault!(
        "holon-file-sync::a-removal-that-landed-is-asked-about-again",
        base.iter()
            .skip(1)
            .any(|b| blocks.iter().any(|s| s.block.id == b.block.id)),
        true
    )
}

/// A property of the file that Holon cannot keep under its name: it would be
/// written as a field with another meaning, or not at all.
fn typed_name(parsed: &Parsed) -> Option<Reason> {
    let typed = |key: &str| {
        // A format gives the keyword of a line as the property `task_state`.
        !matches!(
            BlockWriteField::parse(key),
            Ok(BlockWriteField::Property(_) | BlockWriteField::TaskState)
        )
    };
    let found = parsed.blocks.iter().find_map(|b| {
        let key = b.block.properties.keys().find(|k| typed(k.as_str()))?;
        Some(Reason(format!(
            "the line {:?} has the property {key:?}, a name that Holon keeps for itself; another name repairs this",
            b.block.content
        )))
    });
    planted_faults::fault!(
        "holon-file-sync::a-property-with-the-name-of-a-field-is-written-as-the-field",
        found,
        None
    )
}

/// A first part of the text of an open write can end inside the page id, so the
/// record names its page.
fn parse_shown(
    file: &FileKey,
    text: &str,
    record: Option<&FileRecord>,
    format: &dyn Format,
) -> Result<Parsed, Reason> {
    let mut parsed = format.parse(file, text)?;
    let open = record.and_then(|r| r.open_write.as_ref());
    if open.is_some_and(|w| new_text(w).starts_with(text)) {
        parsed.page = None;
    }
    Ok(parsed)
}

fn parse_page(file: &FileKey, text: &str, facts: &Facts<'_>) -> Result<Parsed, Reason> {
    let parsed = parse_shown(file, text, facts.record, facts.format)?;
    match typed_name(&parsed) {
        Some(reason) => Err(reason),
        None => Ok(parsed),
    }
}

/// The answer was given on the texts that are there now.
fn answer_case(answer: &Answer, facts: &Facts<'_>) -> Option<()> {
    let record = facts.record?;
    let now = Versions {
        file: shown(facts.disk).map(|s| TextHash::of(&s.text)),
        page: page_hash(facts, &record.file),
    };
    planted_faults::fault!(
        "holon-file-sync::f2-an-answer-does-not-compare-the-versions-that-the-user-saw",
        answer.saw == now,
        true
    )
    .then_some(())
}

enum TakeCase<'a> {
    /// Nothing to decide now; the record stays as it is.
    Wait,
    /// Nothing to decide, and the refusal of the record has no reason any more.
    Unrefused,
    Refuse(Cause),
    /// The text of a slot is decided without a take-in: it is no page, or it is
    /// cut in a letter. It goes to a kept copy.
    SlotAside {
        shown: &'a Shown,
        copy: bool,
    },
    /// See [`half_written`]. `copy`: the whole text of the write, when an older
    /// store lacks it.
    HalfWritten {
        shown: &'a Shown,
        copy: Option<Arc<str>>,
    },
    /// Ends an open write.
    Take {
        file: FileKey,
        shown: &'a Shown,
        base: Option<Arc<str>>,
        /// The text before an open write: its values are no edit of the user
        /// either.
        old: Option<Arc<str>>,
        /// `Yes`: an old value in the page is a new one.
        took_off: TookOff,
        /// The text of the last sync when an older store lacks that sync: it
        /// tells only which lines the user deleted in the file.
        lost_sync: Option<Arc<str>>,
        rules_deletes: bool,
        keep_replaced: bool,
        /// A text that goes to a kept copy: the one of an open write or a slot
        /// that an older store lacks.
        open_text: Option<Arc<str>>,
    },
}

fn take_case<'a>(job: &Job, facts: &Facts<'a>) -> TakeCase<'a> {
    if matches!(store_page(facts.view), StorePage::NotNow) {
        return TakeCase::Wait;
    }
    if let Job::TakeSlot(_) = job {
        let slot = facts.slot.expect("a slot job has its slot");
        let shown = match facts.disk {
            DiskSeen::Text(shown) => shown,
            DiskSeen::CutInLetter(shown) => return TakeCase::SlotAside { shown, copy: true },
            _ => return TakeCase::Wait,
        };
        if planted_faults::fault!(
            "holon-file-sync::a-blank-text-in-a-slot-is-taken-in",
            is_blank(&shown.text),
            false
        ) {
            return TakeCase::SlotAside { shown, copy: false };
        }
        let Ok(parsed) = parse_page(&slot.file, &shown.text, facts) else {
            return TakeCase::SlotAside { shown, copy: true };
        };
        // The store went back over a take-in of this slot. No text says which
        // of its lines the user edited, so the store stays.
        let went_back = planted_faults::fault!(
            "holon-file-sync::a-slot-that-an-older-store-lost-counts-as-taken-in",
            went_back(slot, facts),
            false
        );
        return TakeCase::Take {
            file: slot.file.clone(),
            shown,
            base: known_text(planted_faults::fault!(
                "holon-file-sync::f71-the-text-of-an-older-slot-is-compared-with-the-last-sync",
                &slot.old,
                facts.record.map_or(&slot.old, |r| &r.base)
            )),
            old: None,
            took_off: TookOff::No,
            lost_sync: None,
            rules_deletes: planted_faults::fault!(
                "holon-file-sync::f57-a-line-that-is-missing-in-a-slot-counts-as-deleted",
                false,
                true
            ),
            keep_replaced: false,
            open_text: (went_back && only_in_slot(slot, &parsed, facts))
                .then(|| shown.text.clone()),
        };
    }
    let (file, accept_removal) = match job {
        Job::TakeIn(file) => (file.clone(), false),
        Job::Answer(Asked::File(file), answer) => {
            if answer_case(answer, facts).is_none() {
                return TakeCase::Wait;
            }
            match answer.choice {
                Choice::AcceptRemoval => (file.clone(), true),
                Choice::KeepFileCopy => todo!("r2: keep the copy of a second file"),
                Choice::PublishHere => todo!("r3: publish the lines of another page here"),
                Choice::RewriteFromStore | Choice::DiscardFileEdit => {
                    unreachable!("a rewrite is a write")
                }
            }
        }
        _ => unreachable!("{job:?} is no take-in"),
    };
    let open = facts.record.and_then(|r| r.open_write.as_ref());
    let shown = match facts.disk {
        DiskSeen::Text(s) => s,
        // Cut in the middle of the open write, or not touched by it yet.
        DiskSeen::CutInLetter(s)
            if open.is_some_and(|w| {
                new_text(w).starts_with(&*s.text)
                    || matches!(&w.change, FileChange::Exchange { expect, .. } if expect.text == s.text)
            }) =>
        {
            planted_faults::fault!(
                "holon-file-sync::f59-a-text-that-is-cut-in-a-letter-counts-as-cannot-be-read",
                s,
                return TakeCase::Wait
            )
        }
        // No program completes the letter any more.
        DiskSeen::CutInLetter(s)
            if planted_faults::fault!(
                "holon-file-sync::a-page-that-stays-cut-in-a-letter-is-never-refused",
                facts.cut_before == Some((s.stamp, TextHash::of(&s.text)))
                    // A refusal that saw this text proves that it stood before.
                    || planted_faults::fault!(
                        "holon-file-sync::a-refused-cut-text-is-waited-for-again-after-an-edit-of-holon",
                        facts.record.and_then(|r| r.refusal.as_ref()?.saw)
                            == Some(TextHash::of(&s.text)),
                        false
                    ),
                false
            ) && (!shows_base(facts, s) || facts.record.is_some_and(|r| r.being_taken_in.is_some())) =>
        {
            return TakeCase::Refuse(Cause::NoPage(Reason(CUT_IN_LETTER.to_string())));
        }
        // No edit of a person: the write of Holon replaces it.
        DiskSeen::CutInLetter(s)
            if shows_base(facts, s)
                && facts
                    .record
                    .is_some_and(|r| r.being_taken_in.is_none() && r.refusal.is_some()) =>
        {
            return planted_faults::fault!(
                "holon-file-sync::a-refusal-stays-beside-a-cut-text-of-the-last-sync",
                TakeCase::Unrefused,
                TakeCase::Wait
            );
        }
        // No sync had this file, so its absence deletes nothing.
        DiskSeen::Gone(_) if facts.record.is_none_or(|r| matches!(r.base, Base::None)) => {
            return TakeCase::Wait;
        }
        DiskSeen::Gone(_) if open.is_none() => todo!("r2: file gone, page deletion"),
        _ => return TakeCase::Wait,
    };
    let older = planted_faults::fault!(
        "holon-file-sync::f30-a-take-in-does-not-compare-the-version-of-the-store",
        facts.view.older_than_known,
        false
    );
    let lost_the_write = older
        && planted_faults::fault!(
            "holon-file-sync::an-open-write-on-an-older-store-counts-as-written",
            true,
            false
        );
    // Before the parse: a text that is cut in its head is no page.
    if !accept_removal && let Some(new) = half_written(facts) {
        let copy = lost_the_write && !shows_text(facts, &file, &new);
        return TakeCase::HalfWritten {
            shown,
            copy: copy.then(|| new.into()),
        };
    }
    // Before the parse too: a format can refuse a blank text.
    if !accept_removal
        && planted_faults::fault!(
            "holon-file-sync::a-blank-file-takes-the-title-away",
            blanked(shown, facts),
            false
        )
    {
        return TakeCase::Refuse(Cause::Emptied);
    }
    let parsed = match parse_page(&file, &shown.text, facts) {
        Ok(p) => p,
        Err(reason) => return TakeCase::Refuse(Cause::NoPage(reason)),
    };
    let unsure = in_doubt(facts) || facts.record.is_some_and(|r| r.store.is_none());
    // The user saw both texts of now and accepts that the lines go: neither an
    // open write nor an older store makes this unsure.
    if let Some(w) = open.filter(|_| !accept_removal) {
        let expect = text_before(w, facts);
        let new = new_text(w);
        if lost_the_write {
            return TakeCase::Take {
                file,
                shown,
                base: None,
                old: None,
                took_off: TookOff::No,
                lost_sync: None,
                rules_deletes: false,
                keep_replaced: true,
                open_text: (*shown.text != *new).then(|| new.into()),
            };
        }
        let not_begun = facts.took_off == TookOff::No && expect.as_ref() == Some(&shown.text);
        let (base, old): (Arc<str>, _) = if not_begun || *shown.text == *new {
            (shown.text.clone(), None)
        } else {
            (new.into(), expect)
        };
        if planted_faults::fault!(
            "holon-file-sync::f53-the-write-counts-as-done-without-the-compare-with-the-new-text",
            false,
            true
        ) {
            return TakeCase::Take {
                file,
                shown,
                base: Some(shown.text.clone()),
                old: None,
                took_off: TookOff::No,
                lost_sync: None,
                rules_deletes: false,
                keep_replaced: false,
                open_text: None,
            };
        }
        return TakeCase::Take {
            file,
            shown,
            base: Some(base),
            rules_deletes: old.is_some() && !unsure,
            old,
            took_off: facts.took_off,
            lost_sync: None,
            keep_replaced: true,
            open_text: None,
        };
    }
    let record = facts.record;
    let base = match record.map(|r| &r.base) {
        Some(Base::Known { text, .. }) => Some(text.clone()),
        Some(Base::NotKnown(_) | Base::None) | None => None,
    };
    let parsed_base = base
        .as_ref()
        .and_then(|t| facts.format.parse(&file, t).ok());
    // A last sync that is no page says nothing about a line.
    let base = base.filter(|_| {
        planted_faults::fault!(
            "holon-file-sync::a-last-sync-that-is-no-page-lets-an-emptied-file-in",
            parsed_base.is_some(),
            true
        )
    });
    let base_has_lines = parsed_base.is_some_and(|p| p.blocks.len() > 1);
    let store_lines = match store_page(facts.view) {
        StorePage::Here { blocks, .. } if blocks.len() > 1 => Some(blocks),
        _ => None,
    };
    let emptied = planted_faults::fault!(
        "holon-file-sync::a-file-without-lines-and-without-a-base-is-filled-again",
        base.is_none() && store_lines.is_some(),
        false
    );
    let base = if parsed.blocks.len() > 1 {
        base
    } else if accept_removal {
        match (base, store_lines) {
            // The user saw this page and said that its lines go.
            (None, Some(blocks)) => match render(facts.format, &file, blocks) {
                Ok(text) => Some(text),
                Err(reason) => {
                    return TakeCase::Refuse(cannot_write(facts.format, &file, blocks, reason));
                }
            },
            (base, _) => base,
        }
    } else if emptied || (base_has_lines && holds_base_lines(&file, facts)) {
        return TakeCase::Refuse(Cause::Emptied);
    } else {
        base
    };
    let (base, lost_sync) = if older && !accept_removal {
        let lost_sync = planted_faults::fault!(
            "holon-file-sync::a-line-that-the-file-deleted-comes-back-from-an-older-store-without-a-note",
            base,
            None
        );
        (None, lost_sync)
    } else {
        (base, None)
    };
    TakeCase::Take {
        file,
        shown,
        base,
        old: None,
        took_off: TookOff::No,
        // Only a line with its value of the last sync goes from an older
        // store, so no text is lost in a doubt.
        rules_deletes: accept_removal || lost_sync.is_some() || !unsure,
        lost_sync,
        keep_replaced: unsure
            && planted_faults::fault!(
                "holon-file-sync::f29-after-a-crash-a-replaced-text-is-not-kept",
                true,
                false
            ),
        open_text: None,
    }
}

fn is_blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// The file lost all its text: a program can have emptied it before it writes
/// the new one. The text of the last sync itself is not lost.
fn blanked(shown: &Shown, facts: &Facts<'_>) -> bool {
    let base = facts.record.and_then(|r| known_text(&r.base));
    let page_has_text = match store_page(facts.view) {
        StorePage::Here { blocks, .. } => blocks.len() > 1 || !is_blank(&blocks[0].block.title()),
        _ => false,
    };
    is_blank(&shown.text)
        && base.as_ref() != Some(&shown.text)
        && (page_has_text || base.is_some_and(|t| !is_blank(&t)))
}

/// The store does not contain the last take-in of this slot.
fn went_back(slot: &SlotRow, facts: &Facts<'_>) -> bool {
    slot.store.is_some() && facts.view.older_than_known
}

/// The slot has a value that neither the store nor a text that Holon knew for
/// the page has.
fn only_in_slot(slot: &SlotRow, parsed: &Parsed, facts: &Facts<'_>) -> bool {
    let (file, page) = (&slot.file, &slot.page);
    let store = shown_page(facts, file, page);
    let base = base_now(file, page, facts).unwrap_or_default().blocks;
    let written = facts
        .record
        .and_then(|r| r.open_write.as_ref())
        .and_then(|w| facts.format.parse(file, &new_text(w)).ok())
        .map_or_else(Vec::new, |p| old_blocks(file, page, &p, &base));
    let job = Job::TakeSlot(slot.name.clone());
    let (in_slot, ..) = ids_now(&job, file, parsed, facts);
    lines::has_other_value(&in_slot.blocks, &[&store, &base, &written])
}

/// The store can hold a text of the file that neither the base nor the file
/// shows. A take-in of the same text again needs no special rule: the store
/// has the base, that text, or an edit of Holon.
fn in_doubt(facts: &Facts<'_>) -> bool {
    match facts.record.and_then(|r| r.being_taken_in) {
        None => false,
        Some(TakenText::NotKnown) => true,
        Some(TakenText::Known(text)) => planted_faults::fault!(
            "holon-file-sync::the-same-text-again-counts-as-in-doubt",
            shown(facts.disk).map(|s| TextHash::of(&s.text)) != Some(text),
            true
        ),
    }
}

fn known_text(base: &Base) -> Option<Arc<str>> {
    match base {
        Base::Known { text, .. } => Some(text.clone()),
        Base::None | Base::NotKnown(_) => None,
    }
}

fn new_text(write: &OpenWrite) -> String {
    match &write.change {
        FileChange::New { text, .. } | FileChange::Exchange { text, .. } => text.to_string(),
        FileChange::Remove { .. } => todo!("r2: an open removal"),
    }
}

/// The page had this text before the write. A new file has no text before it
/// but the one of the last sync.
fn text_before(write: &OpenWrite, facts: &Facts<'_>) -> Option<Arc<str>> {
    match &write.change {
        FileChange::Exchange { expect, .. } => Some(expect.text.clone()),
        FileChange::New { .. } => facts.record.and_then(|r| known_text(&r.base)),
        FileChange::Remove { .. } => todo!("r2: an open removal"),
    }
}

/// The whole text of an open write that stopped in the middle: the page shows
/// a first part of it, which holds nothing from the user. Not for a page that
/// the store does not have, because no write would complete that file.
fn half_written(facts: &Facts<'_>) -> Option<String> {
    let write = facts.record?.open_write.as_ref()?;
    let StorePage::Here { .. } = store_page(facts.view) else {
        return None;
    };
    let shown = shown(facts.disk)?;
    let new = new_text(write);
    let first_part = planted_faults::fault!(
        "holon-file-sync::f58-a-first-part-of-holons-text-counts-as-an-edit-of-the-user",
        new.starts_with(&*shown.text) && *shown.text != *new,
        false
    );
    // A file that ends in the middle of a letter is not the whole text of
    // before.
    let cut = matches!(facts.disk, DiskSeen::CutInLetter(_));
    (first_part && (cut || text_before(write, facts).as_ref() != Some(&shown.text))).then_some(new)
}

/// The page of the store gives exactly this text.
fn shows_text(facts: &Facts<'_>, file: &FileKey, text: &str) -> bool {
    page_hash(facts, file) == Some(TextHash::of(text))
}

fn job_file(job: &Job, facts: &Facts<'_>) -> FileKey {
    match job {
        Job::TakeIn(file) | Job::Answer(Asked::File(file), _) => file.clone(),
        Job::TakeSlot(_) => facts.slot.expect("a slot job has its slot").file.clone(),
        _ => unreachable!("{job:?} is no take-in"),
    }
}

fn take_plan(job: &Job, facts: &Facts<'_>) -> Plan {
    match take_case(job, facts) {
        TakeCase::Wait => nothing(facts),
        TakeCase::Unrefused => {
            let mut plan = nothing(facts);
            plan.marks.refusal = None;
            plan
        }
        TakeCase::Refuse(cause) => refused(cause, job, facts),
        TakeCase::SlotAside { shown, copy } => aside(shown, copy, facts),
        TakeCase::HalfWritten { shown, copy } => {
            let mut plan = nothing(facts);
            plan.copies.extend(copy.map(|text| {
                let record = facts.record.expect("an open write is in a record");
                KeptCopy {
                    beside: Some(record.file.clone()),
                    page: record.page.clone(),
                    text,
                }
            }));
            plan.marks.base = Some(Base::Known {
                text: shown.text.clone(),
                stamp: Some(shown.stamp),
            });
            plan
        }
        case @ TakeCase::Take { shown, .. } => match taken(&case, job, facts) {
            Ok(plan) => plan,
            Err(_) if matches!(job, Job::TakeSlot(_)) => aside(shown, true, facts),
            Err(cause) => refused(cause, job, facts),
        },
    }
}

fn refused(cause: Cause, job: &Job, facts: &Facts<'_>) -> Plan {
    let file = job_file(job, facts);
    let mut plan = nothing(facts);
    plan.marks.refusal = Some(Refusal {
        cause,
        saw: shown(facts.disk).map(|s| TextHash::of(&s.text)),
        page: refused_page(facts, &file),
    });
    plan
}

/// The plan for a slot text that the store refuses: it stays in the slot, a
/// copy of it is kept, and its row is decided.
pub(crate) fn refused_slot(facts: &Facts<'_>) -> Plan {
    let shown = shown(facts.disk).expect("a slot text that the store refused was read");
    let copy = planted_faults::fault!(
        "holon-file-sync::refused-slot-text-has-no-copy",
        true,
        false
    );
    aside(shown, copy, facts)
}

/// A slot text that is decided and not taken in. It stays in the slot.
fn aside(shown: &Shown, copy: bool, facts: &Facts<'_>) -> Plan {
    let slot = facts.slot.expect("a slot job has its slot");
    let mut plan = nothing(facts);
    if copy {
        plan.copies.push(KeptCopy {
            beside: Some(slot.file.clone()),
            page: slot.page.clone(),
            text: shown.text.clone(),
        });
    }
    plan.marks.base = Some(slot.old.clone());
    plan
}

// Built once for each refused text, on a cold path.
#[allow(clippy::result_large_err)]
fn taken(case: &TakeCase<'_>, job: &Job, facts: &Facts<'_>) -> Result<Plan, Cause> {
    let TakeCase::Take {
        file,
        shown,
        base,
        old,
        took_off,
        lost_sync,
        rules_deletes,
        keep_replaced,
        open_text,
    } = case
    else {
        unreachable!("only a take-in has lines")
    };
    let parsed = parse_shown(file, &shown.text, facts.record, facts.format)
        .expect("take_case parsed this text");
    let page = page_for(file, facts.record, Some(&parsed));
    let (mut now, compared, compared_ids) = ids_now(job, file, &parsed, facts);
    if is_blank(&shown.text)
        && let StorePage::Here { blocks, .. } = store_page(facts.view)
        && planted_faults::fault!(
            "holon-file-sync::the-answer-to-a-blank-file-takes-the-title-away",
            true,
            false
        )
    {
        now.blocks[0] = blocks[0].clone();
    }
    // A text that does not parse gives no base: no line of it is deleted.
    let blocks_of = |text: &Arc<str>| match facts.format.parse(file, text) {
        Ok(p) => {
            let first = lines::Known {
                given: &[],
                text: &compared,
                text_without_id: &compared_ids,
                store: &now.blocks,
            };
            lines::with_ids(file, &page, &p, &first, false, None).blocks
        }
        Err(_) => Vec::new(),
    };
    let base_blocks = base.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let old_blocks = old.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let lost_blocks = lost_sync.as_ref().map(blocks_of).filter(|b| !b.is_empty());
    let (store_blocks, doc, below) = match store_page(facts.view) {
        StorePage::Here {
            doc, blocks, below, ..
        } => (Some(blocks), doc.clone(), below),
        // Only a sync that the store contains proves that the page was deleted.
        StorePage::Absent
            if facts.view.older_than_known
                || facts.record.is_none_or(|r| known_text(&r.base).is_none()) =>
        {
            (None, StoreDoc::Global, &[][..])
        }
        StorePage::Absent => todo!("r2: page gone, file removal"),
        StorePage::NotNow => unreachable!("take_case waits for a page that is not loaded"),
    };
    let file_side = lines::Side::new(&now.blocks);
    let base_side = base_blocks.as_deref().map(lines::Side::new);
    let old_side = old_blocks.as_deref().map(lines::Side::new);
    let lost_side = lost_blocks.as_deref().map(lines::Side::new);
    let store_side = store_blocks.map(lines::Side::new);
    // An id that was made is free also in a share that is not loaded
    // (`lines::free`).
    let fresh: BTreeSet<&LineId> = now
        .new_ids
        .iter()
        .map(|n| &n.id)
        .filter(|id| !now.taken.contains(*id))
        .collect();
    let store_lines: BTreeMap<LineId, LineNow> = facts
        .view
        .lines
        .iter()
        .map(|(id, line)| match line {
            LineNow::NotLoaded if fresh.contains(id) => (id.clone(), LineNow::NotHeld),
            _ => (id.clone(), line.clone()),
        })
        .collect();
    let by_id = |blocks: Vec<StoredBlock>| -> BTreeMap<LineId, StoredBlock> {
        blocks
            .into_iter()
            .map(|b| (b.block.id.clone(), b))
            .collect()
    };
    let shown_store = LazyCell::new(|| {
        shown_blocks(facts.format, file, &page, store_blocks?)
            .ok()
            .map(by_id)
    });
    let each_alone = LazyCell::new(|| {
        by_id(store_blocks.map_or_else(Vec::new, |b| shown_alone(facts.format, file, b)))
    });
    let slot_texts = LazyCell::new(|| {
        facts
            .slots
            .iter()
            .filter(|row| row.changed.is_some())
            .filter_map(|row| match &row.old {
                Base::Known { text, stamp } => {
                    // The row does not say which values its user changed, so an
                    // edit in the page does not give way.
                    let later = matches!(job, Job::TakeSlot(_))
                        && stamp.is_some_and(|s| s.modified_ns > shown.stamp.modified_ns);
                    let saved_later = planted_faults::fault!(
                        "holon-file-sync::a-slot-text-goes-over-the-value-of-a-later-save",
                        later,
                        false
                    );
                    Some((blocks_of(text), saved_later))
                }
                Base::None | Base::NotKnown(_) => None,
            })
            .collect::<Vec<_>>()
    });
    let meaning = lines::meaning(
        &file_side,
        base_side.as_ref(),
        old_side.as_ref().filter(|_| *took_off != TookOff::Yes),
        store_side.as_ref(),
        &store_lines,
        below,
        &lines::Rules {
            // A text before the write that does not parse names no line.
            deletes: *rules_deletes && old.is_some() == old_side.is_some(),
            deleted_from: planted_faults::fault!(
                "holon-file-sync::a-line-that-the-open-write-deletes-counts-as-deleted-in-the-file",
                lost_side.as_ref().or(base_side.as_ref()),
                old_side
                    .as_ref()
                    .or(lost_side.as_ref())
                    .or(base_side.as_ref())
            ),
            keep_replaced: *keep_replaced,
            before_write: old_side.as_ref(),
            old_in_doubt: *took_off == TookOff::NotKnown,
            slot: matches!(job, Job::TakeSlot(_)),
            store_stands: planted_faults::fault!(
                "holon-file-sync::a-slot-without-an-old-text-changes-values-of-holon",
                matches!(job, Job::TakeSlot(_)) && base_side.is_none(),
                false
            ),
            brought_back: matches!(job, Job::TakeIn(_)) && in_doubt(facts),
            // A page or a store that lacks the first try says nothing about
            // Holon, and a store of the version of the last sync lacks it.
            tried_before: matches!(job, Job::TakeIn(_))
                && store_blocks.is_some()
                && !facts.view.older_than_known
                && planted_faults::fault!(
                    "holon-file-sync::a-store-without-a-change-since-the-mark-counts-as-an-edit",
                    facts.record.and_then(|r| r.store.as_ref()) != Some(&facts.view.version),
                    true
                )
                && facts.record.and_then(|r| r.being_taken_in)
                    == Some(TakenText::Known(TextHash::of(&shown.text))),
            shown: &|id| shown_store.as_ref()?.get(id).cloned(),
            shown_alone: &|id| {
                shown_store
                    .as_ref()
                    .unwrap_or_else(|| &*each_alone)
                    .get(id)
                    .cloned()
            },
            in_slots: &|id| {
                let line = |(blocks, saved_later): &(Vec<StoredBlock>, bool)| {
                    let line = blocks.iter().find(|b| b.block.id == *id)?.clone();
                    Some(lines::InSlot {
                        line,
                        saved_later: *saved_later,
                    })
                };
                slot_texts.iter().filter_map(line).collect()
            },
            is_layout: &|property| facts.format.is_layout(property),
            merge: facts.merge,
        },
    );
    let mut copies = Vec::new();
    if meaning.store_loses
        && let Some(blocks) = store_blocks
    {
        copies.push(KeptCopy {
            beside: Some(file.clone()),
            page: page.clone(),
            text: render(facts.format, file, blocks)
                .map_err(|reason| cannot_write(facts.format, file, blocks, reason))?,
        });
    }
    if meaning.file_loses {
        copies.push(KeptCopy {
            beside: Some(file.clone()),
            page: page.clone(),
            text: shown.text.clone(),
        });
    }
    if let Some(text) = open_text {
        copies.push(KeptCopy {
            beside: Some(file.clone()),
            page: page.clone(),
            text: text.clone(),
        });
    }
    let copies = planted_faults::fault!(
        "holon-file-sync::f15-the-side-that-loses-is-not-kept",
        copies,
        Vec::new()
    );
    let act = if meaning.writes.is_empty() {
        Act::Nothing
    } else {
        let expects = planted_faults::fault!(
            "holon-file-sync::f1-apply-does-not-compare-the-expected-values",
            meaning.expects,
            Vec::new()
        );
        Act::Store(StoreChange {
            doc: doc.clone(),
            expects: expects.into_iter().map(|e| (doc.clone(), e)).collect(),
            writes: meaning.writes,
        })
    };
    let follows = facts.format.follows(file, &shown.text);
    let mut owes = facts.record.map(|r| r.owes.clone()).unwrap_or_default();
    if follows.rows {
        owes.insert(Owed::Rows);
    }
    if follows.images {
        owes.insert(Owed::Images);
    }
    let owes = planted_faults::fault!(
        "holon-file-sync::f37-owes-is-not-in-the-record",
        owes,
        BTreeSet::new()
    );
    let lines = facts
        .record
        .map(|r| {
            r.lines
                .iter()
                .filter(|(id, _)| file_side.has(id))
                .map(|(id, m)| (id.clone(), m.clone()))
                .collect()
        })
        .unwrap_or_default();
    let base_text = match job {
        Job::TakeSlot(_) => slot_old(facts, file, &now.blocks, base_blocks.as_deref(), shown),
        _ => shown.text.clone(),
    };
    // A save without a change is no later save of the values.
    let base_stamp = match facts.slot.map(|slot| &slot.old) {
        Some(Base::Known { text, stamp })
            if planted_faults::fault!(
                "holon-file-sync::a-slot-text-that-is-saved-again-counts-as-a-later-save",
                *text == base_text,
                false
            ) =>
        {
            *stamp
        }
        _ => Some(shown.stamp),
    };
    Ok(Plan {
        copies,
        act,
        marks: Marks {
            lines,
            new_ids: now.new_ids,
            refusal: None,
            waits: Vec::new(),
            owes,
            base: Some(Base::Known {
                text: base_text,
                stamp: base_stamp,
            }),
        },
        notes: merged_notes(facts.notes, &meaning.notes, &meaning.touched),
    })
}

/// A page of the store as its file would show it.
fn shown_blocks(
    format: &dyn Format,
    file: &FileKey,
    page: &PageId,
    blocks: &[StoredBlock],
) -> Result<Vec<StoredBlock>, Reason> {
    let parsed = render(format, file, blocks).and_then(|text| format.parse(file, &text))?;
    Ok(lines::with_ids(file, page, &parsed, &lines::Known::default(), false, None).blocks)
}

/// The page as its file would show it with this line only.
fn only_line(
    format: &dyn Format,
    file: &FileKey,
    page: &StoredBlock,
    line: &StoredBlock,
) -> Result<Vec<StoredBlock>, Reason> {
    let id = &page.block.id;
    let mut line = line.clone();
    line.block.parent_id = id.clone();
    line.place = Place {
        parent: id.clone(),
        after: None,
    };
    shown_blocks(format, file, id, &[page.clone(), line])
}

/// Why this page of Holon has no text. Names the first line that has none
/// alone; lines that only fail together leave the reason of the format.
fn cannot_write(
    format: &dyn Format,
    file: &FileKey,
    blocks: &[StoredBlock],
    reason: Reason,
) -> Cause {
    planted_faults::fault!(
        "holon-file-sync::a-text-of-holon-that-cannot-be-written-asks-for-the-file-again",
        {
            let named = blocks[1..].iter().find_map(|b| {
                let why = only_line(format, file, &blocks[0], b).err()?;
                Some(Reason(format!(
                    "the line {} cannot be written: {}",
                    b.block.id, why.0
                )))
            });
            Cause::CannotWrite(named.unwrap_or(reason))
        },
        Cause::NoPage(reason)
    )
}

/// The lines of a page that cannot be rendered whole, each one as its file
/// would show it as the only line. A line that cannot be rendered is left out.
fn shown_alone(format: &dyn Format, file: &FileKey, blocks: &[StoredBlock]) -> Vec<StoredBlock> {
    planted_faults::fault!(
        "holon-file-sync::one-bad-line-hides-what-the-file-shows-of-the-others",
        blocks[1..]
            .iter()
            .filter_map(|b| {
                let alone = only_line(format, file, &blocks[0], b).ok()?;
                alone.into_iter().find(|a| a.block.id == b.block.id)
            })
            .collect(),
        Vec::new()
    )
}

/// The next old text of a slot: the text that was taken in, with the lines of
/// the old text that it lacked at their place (`OldMoves`).
fn slot_old(
    facts: &Facts<'_>,
    file: &FileKey,
    now: &[StoredBlock],
    old: Option<&[StoredBlock]>,
    shown: &Shown,
) -> Arc<str> {
    let has: BTreeSet<&LineId> = now.iter().map(|b| &b.block.id).collect();
    let lacking: Vec<StoredBlock> = old
        .unwrap_or_default()
        .iter()
        .skip(1)
        .filter(|b| !has.contains(&b.block.id))
        .cloned()
        .collect();
    if lacking.is_empty() {
        return shown.text.clone();
    }
    // shortcut: a page that cannot be rendered keeps only the text that was
    // taken in
    render(facts.format, file, &lines::with_kept(now, &lacking))
        .unwrap_or_else(|_| shown.text.clone())
}

/// The notes of all files after the job: a new note replaces the one of its
/// line, and a note ends when the user touched its line.
fn merged_notes(
    before: &[LineNote],
    new: &[LineNote],
    touched: &BTreeSet<LineId>,
) -> Vec<LineNote> {
    let line = |n: &LineNote| match n {
        LineNote::PutBack { line, .. } | LineNote::Overruled { line, .. } => Some(line.clone()),
        LineNote::MovedTo { .. } => None,
    };
    let renewed: BTreeSet<LineId> = new.iter().filter_map(line).collect();
    before
        .iter()
        .filter(|n| line(n).is_none_or(|l| !touched.contains(&l) && !renewed.contains(&l)))
        .chain(new)
        .cloned()
        .collect()
}

fn saved_at(stamp: &Stamp) -> WallTime {
    let ms = stamp.modified_ns.div_euclid(1_000_000);
    WallTime(i64::try_from(ms).expect("the time of a file fits"))
}

/// Reads only the plan, the end of its act and the version of the view:
/// nothing is decided a second time after the act.
fn conclude_take(job: &Job, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    let file = job_file(job, facts);
    let landed = match end {
        ActEnd::Nothing => None,
        ActEnd::Store(Ok(Applied::Done(no))) => Some(no),
        ActEnd::Store(Ok(Applied::Stale(_))) | ActEnd::Store(Err(_)) => return After::default(),
        ActEnd::Store(Ok(Applied::Never(refusal))) => {
            if let Job::TakeSlot(_) = job {
                unreachable!("carry_out sets a refused slot text aside first: {refusal}")
            }
            let cause = Cause::NoPage(Reason(format!("the store refuses this text: {refusal}")));
            return conclude_take(job, refused(cause, job, facts), ActEnd::Nothing, facts);
        }
        ActEnd::File(end) => unreachable!("a take-in changes no file: {end:?}"),
    };
    let store = landed.map(|no| {
        let Act::Store(change) = &plan.act else {
            unreachable!("a store change landed")
        };
        (change.doc.clone(), no)
    });
    let mut changes = Vec::new();
    if plan.notes != facts.notes {
        changes.push(RecordChange::Notes(plan.notes.clone()));
    }
    if let Job::TakeSlot(_) = job {
        let slot = facts.slot.expect("a slot job has its slot");
        if let Some(old) = plan.marks.base {
            let shown = shown(facts.disk).expect("a decided slot text was read");
            let went_back = went_back(slot, facts);
            let version = Some(facts.view.version.clone());
            let (changed, store) = if went_back && plan.copies.iter().any(|c| c.text == shown.text)
            {
                (None, None)
            } else if known_text(&old) != known_text(&slot.old) {
                (Some(saved_at(&shown.stamp)), version)
            } else if went_back
                && planted_faults::fault!(
                    "holon-file-sync::a-blank-text-in-a-slot-ends-the-compare-with-an-older-store",
                    !is_blank(&shown.text),
                    true
                )
            {
                (slot.changed, version)
            } else {
                // Also a text that is put aside, which leaves the old text.
                (slot.changed, slot.store.clone())
            };
            let new_ids = if known_text(&old) == known_text(&slot.old) {
                slot.new_ids.clone()
            } else {
                plan.marks.new_ids
            };
            changes.push(RecordChange::Slot(SlotRow {
                new_ids,
                changed,
                store,
                old: planted_faults::fault!(
                    "holon-file-sync::f72-the-text-of-a-slot-is-compared-with-its-first-old-text-again-after-a-take-in",
                    old,
                    slot.old.clone()
                ),
                decided: planted_faults::fault!(
                    "holon-file-sync::f62-the-mark-says-taken-not-which-text",
                    (shown.stamp, TextHash::of(&shown.text)),
                    slot.decided
                ),
                ..slot.clone()
            }));
        }
        return After {
            changes,
            store,
            seen: Vec::new(),
        };
    }
    let Some(base) = plan.marks.base else {
        // The same refusal again: its record tells the net that it was decided
        // for the page of now.
        let again = !matches!(store_page(facts.view), StorePage::NotNow)
            && shown(facts.disk).is_some_and(|s| {
                plan.marks.refusal.as_ref().and_then(|r| r.saw) == Some(TextHash::of(&s.text))
            });
        if again || plan.marks.refusal != facts.record.and_then(|r| r.refusal.clone()) {
            let parsed = shown(facts.disk).and_then(|s| facts.format.parse(&file, &s.text).ok());
            let page = planted_faults::fault!(
                "holon-file-sync::a-refused-first-take-in-names-no-page",
                page_for(&file, facts.record, parsed.as_ref()),
                facts
                    .record
                    .map_or_else(|| lines::page_of_file(&file), |r| r.page.clone())
            );
            let record = facts.record.cloned();
            changes.push(RecordChange::Record(Arc::new(FileRecord {
                page: page.clone(),
                refusal: plan.marks.refusal,
                ..record.unwrap_or_else(|| new_record(&file, page))
            })));
        }
        return After {
            changes,
            store,
            seen: Vec::new(),
        };
    };
    let Base::Known { text, .. } = &base else {
        unreachable!("a take-in has the text that it took in")
    };
    let page = page_for(
        &file,
        facts.record,
        // The first part of a page can be no page.
        parse_shown(&file, text, facts.record, facts.format)
            .ok()
            .as_ref(),
    );
    let new_page = matches!(&plan.act, Act::Store(c) if c.writes.iter().any(
        |w| matches!(w, BlockWrite::Create { block, .. } if block.block.id == page)
    ));
    let record = FileRecord {
        file: file.clone(),
        page: page.clone(),
        base: planted_faults::fault!(
            "holon-file-sync::a-take-in-that-landed-before-its-page-was-damaged-saves-another-text-as-its-base",
            base,
            match facts.view.pages.first() {
                Some(PageView::Damaged { .. }) if landed.is_some() => facts.record.map_or_else(
                    || Base::NotKnown(Reason("planted".into())),
                    |r| r.base.clone()
                ),
                _ => base,
            }
        ),
        store: Some(facts.view.version.clone()),
        format: Some(facts.format.version()),
        being_taken_in: None,
        open_write: None,
        lines: plan.marks.lines,
        new_ids: plan.marks.new_ids,
        refusal: None,
        waits: plan.marks.waits,
        owes: plan.marks.owes,
    };
    changes.push(RecordChange::Record(Arc::new(record)));
    if new_page && let Some(no) = landed {
        changes.push(RecordChange::History { page, no });
    }
    After {
        changes,
        store,
        seen: vec![(file, facts.disk.clone())],
    }
}

enum WriteCase<'a> {
    Wait,
    Refuse(Cause),
    /// The file at the path of a page without a file holds a text that is no
    /// page. The user can put the page over it.
    NoPageAt(FileKey, Reason),
    /// The file is taken in before the next write: the store is older than the
    /// record, or it lacks a line of the base without a proof.
    TakeFirst,
    /// The file already shows the store.
    Settle(&'a Shown),
    Write {
        change: FileChange,
        lines: BTreeSet<LineId>,
        copies: Vec<KeptCopy>,
    },
}

fn write_case<'a>(facts: &Facts<'a>) -> WriteCase<'a> {
    match write_case_with(facts, false) {
        // The refusal would hold back an edit of the user that no take-in saw.
        WriteCase::Refuse(_) if shown(facts.disk).is_some_and(|s| !shows_base(facts, s)) => {
            WriteCase::Wait
        }
        case => case,
    }
}

fn shows_base(facts: &Facts<'_>, shown: &Shown) -> bool {
    facts
        .record
        .and_then(|r| known_text(&r.base))
        .is_some_and(|base| base == shown.text)
}

/// The answer of the user puts the store over the text of the file.
fn rewrite_case<'a>(answer: &Answer, facts: &Facts<'a>) -> WriteCase<'a> {
    match answer_case(answer, facts) {
        Some(()) => write_case_with(facts, true),
        None => WriteCase::Wait,
    }
}

/// The store does not have the page.
fn write_case_of_absent<'a>(facts: &Facts<'a>) -> WriteCase<'a> {
    let Some(record) = facts.record else {
        return WriteCase::Wait;
    };
    let base = known_text(&record.base);
    match facts.disk {
        _ if !facts.view.older_than_known => match base {
            Some(_) => todo!("r2: page gone, file removal"),
            None => WriteCase::Wait,
        },
        DiskSeen::Text(_) if base.is_some() => WriteCase::TakeFirst,
        // The text of an open write can be the only one of the page: the write
        // itself takes the old file off its path. Without one, a person did.
        DiskSeen::Gone(_) => {
            let open = planted_faults::fault!(
                "holon-file-sync::a-page-that-no-store-has-waits-beside-a-free-path",
                record.open_write.as_ref(),
                None
            );
            let text = planted_faults::fault!(
                "holon-file-sync::a-page-without-an-open-write-comes-back",
                open.map(|w| new_text(w).into()),
                open.map(|w| new_text(w).into()).or(base)
            );
            text.map_or(WriteCase::Wait, |text| WriteCase::Write {
                change: FileChange::New {
                    path: record.file.clone(),
                    text,
                },
                lines: open.map_or_else(BTreeSet::new, |w| w.lines.clone()),
                copies: Vec::new(),
            })
        }
        _ => WriteCase::Wait,
    }
}

fn write_case_with<'a>(facts: &Facts<'a>, rewrite: bool) -> WriteCase<'a> {
    let (above, blocks) = match store_page(facts.view) {
        StorePage::Here { above, blocks, .. } => (above, blocks),
        StorePage::Absent => return write_case_of_absent(facts),
        StorePage::NotNow => return WriteCase::Wait,
    };
    let open = facts.record.and_then(|r| r.open_write.as_ref());
    // The page went away while a write of it was open: this write makes the
    // file again. There is no text to take in first.
    let comes_back = matches!(facts.disk, DiskSeen::Gone(_))
        && planted_faults::fault!(
            "holon-file-sync::f55-an-absent-page-counts-as-gone-while-a-write-is-open",
            open.is_some(),
            false
        );
    let older = facts.record.is_some_and(|r| !matches!(r.base, Base::None))
        && planted_faults::fault!(
            "holon-file-sync::f30-a-write-does-not-compare-the-version-of-the-store",
            facts.view.older_than_known,
            false
        );
    let lacking_is_deleted = planted_faults::fault!(
        "holon-file-sync::f19-a-line-that-an-older-store-lacks-counts-as-deleted",
        false,
        true
    );
    if older && !comes_back && !rewrite && !lacking_is_deleted {
        return WriteCase::TakeFirst;
    }
    let file = match facts.record {
        Some(r) => r.file.clone(),
        None => {
            let titles: Vec<String> = above
                .iter()
                .chain(std::iter::once(&blocks[0].block))
                .map(|b| b.title())
                .collect();
            let titles: Vec<&str> = titles.iter().map(String::as_str).collect();
            match facts.format.page_file(&titles) {
                Ok(file) => file,
                Err(reason) => return WriteCase::Refuse(Cause::NoPath(reason)),
            }
        }
    };
    if !facts.format.writes(&file) {
        let first = planted_faults::fault!(
            "holon-file-sync::a-page-whose-file-holon-cannot-write-waits-without-a-notice",
            facts.record.is_none(),
            false
        );
        return if first {
            WriteCase::Refuse(Cause::NoPath(Reason(format!(
                "the page belongs in {}, and Holon can only read files of this kind",
                file.as_str()
            ))))
        } else {
            WriteCase::Wait
        };
    }
    let page = &blocks[0].block.id;
    let store = || shown_page(facts, &file, page);
    let base_blocks = match base_ids(&file, page, facts.record, store, None, facts.format) {
        Ok(base) => base.blocks,
        Err(_) if rewrite => Vec::new(),
        // Each text that is taken in or written whole is a page of this version
        // of the format, so this one is the first part of a write.
        Err(_)
            if planted_faults::fault!(
                "holon-file-sync::a-page-that-is-cut-in-its-head-is-taken-in-before-the-next-write",
                facts
                    .record
                    .is_some_and(|r| r.format == Some(facts.format.version())),
                false
            ) =>
        {
            Vec::new()
        }
        Err(_) => return WriteCase::TakeFirst,
    };
    // A line of the base leaves the file only with a proof.
    let on_page: BTreeSet<&LineId> = blocks.iter().map(|b| &b.block.id).collect();
    let mut kept = Vec::new();
    let mut lacks = facts.view.older_than_known;
    for b in base_blocks
        .iter()
        .skip(1)
        .filter(|b| !on_page.contains(&b.block.id))
    {
        match facts
            .view
            .lines
            .get(&b.block.id)
            .expect("decide asked for each line of the base")
        {
            LineNow::Deleted => {}
            LineNow::NotReachable(_) | LineNow::NotLoaded => kept.push(b.clone()),
            LineNow::NotHeld if comes_back || rewrite || lacking_is_deleted => lacks = true,
            LineNow::NotHeld => return WriteCase::TakeFirst,
            LineNow::Elsewhere { .. } => todo!("r2: a line of this file lives on another page"),
            LineNow::Here(_) => panic!(
                "the store view says {} is on the page, and the page does not hold it",
                b.block.id
            ),
        }
    }
    let page_blocks = lines::with_kept(blocks, &kept);
    let refuse =
        |reason| WriteCase::Refuse(cannot_write(facts.format, &file, &page_blocks, reason));
    let text = match render(facts.format, &file, &page_blocks) {
        Ok(text) => text,
        Err(reason) => return refuse(reason),
    };
    let new_blocks = match facts.format.parse(&file, &text) {
        Ok(p) => lines::with_ids(&file, page, &p, &lines::Known::default(), false, None).blocks,
        Err(reason) => return refuse(reason),
    };
    let shown_ids: BTreeSet<&LineId> = new_blocks.iter().map(|b| &b.block.id).collect();
    if let Some(lost) = page_blocks
        .iter()
        .map(|b| &b.block.id)
        .find(|id| !shown_ids.contains(id))
    {
        return WriteCase::Refuse(Cause::WouldLose { line: lost.clone() });
    }
    let base_fields: BTreeMap<&LineId, BTreeMap<String, holon_api::Value>> = base_blocks
        .iter()
        .map(|b| (&b.block.id, lines::fields(&b.block)))
        .collect();
    let changed: BTreeSet<LineId> = blocks
        .iter()
        .skip(1)
        .filter(|b| base_fields.get(&b.block.id) != Some(&lines::fields(&b.block)))
        .map(|b| b.block.id.clone())
        .collect();
    let cut = matches!(facts.disk, DiskSeen::CutInLetter(_));
    let copy_of = |text| KeptCopy {
        beside: Some(file.clone()),
        page: page.clone(),
        text,
    };
    // A text without a parse holds no value that can be found again.
    let blocks_of = |text: &str| {
        let parsed = facts.format.parse(&file, text).ok()?;
        Some(old_blocks(&file, page, &parsed, &base_blocks))
    };
    let has_other_value = |text: &str, kept: &[&[StoredBlock]]| {
        planted_faults::fault!(
            "holon-file-sync::a-value-of-another-line-counts-as-the-one-of-this-line",
            blocks_of(text).is_none_or(|text| lines::has_other_value(&text, kept)),
            blocks_of(text).is_none_or(|text| {
                let values = |b: &StoredBlock| lines::fields(&b.block);
                let held: Vec<_> = kept.iter().copied().flatten().map(values).collect();
                (text.iter().flat_map(values))
                    .any(|(k, v)| held.iter().all(|h| h.get(&k) != Some(&v)))
            })
        )
    };
    match facts.disk {
        // A file that no record knows is taken in, also with the text of the
        // page.
        DiskSeen::Text(shown) if facts.record.is_none() => {
            match facts.format.parse(&file, &shown.text) {
                Ok(_) => WriteCase::Wait,
                Err(reason) => WriteCase::NoPageAt(file, reason),
            }
        }
        // A text that Holon did not write to its end is written again.
        DiskSeen::CutInLetter(shown) if !rewrite && !shows_base(facts, shown) => WriteCase::Wait,
        DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) => {
            if !cut && *shown.text == *text {
                return WriteCase::Settle(shown);
            }
            let shows_base = shows_base(facts, shown);
            if !rewrite && !shows_base {
                return WriteCase::Wait;
            }
            let mut copies = Vec::new();
            if rewrite {
                let last = match open {
                    Some(write) => Some(new_text(write).into()),
                    None => facts.record.and_then(|r| known_text(&r.base)),
                };
                copies.push(copy_of(shown.text.clone()));
                copies.extend(
                    last.filter(|last| {
                        planted_faults::fault!(
                            "holon-file-sync::a-line-that-only-the-last-sync-has-goes-without-a-copy",
                            lacks
                                && has_other_value(
                                    last,
                                    &[&new_blocks, &blocks_of(&shown.text).unwrap_or_default()],
                                ),
                            false
                        )
                    })
                    .map(copy_of),
                );
            }
            WriteCase::Write {
                change: FileChange::Exchange {
                    path: file.clone(),
                    expect: shown.clone(),
                    text,
                },
                lines: changed,
                copies,
            }
        }
        DiskSeen::Gone(_)
            if comes_back || facts.record.is_none_or(|r| matches!(r.base, Base::None)) =>
        {
            let went_back = planted_faults::fault!(
                "holon-file-sync::the-text-of-an-open-write-is-kept-though-holon-changed-it",
                lacks,
                true
            );
            let copies = open
                .map(new_text)
                .filter(|open_text| went_back && has_other_value(open_text, &[&new_blocks]))
                .map(|text| copy_of(text.into()))
                .into_iter()
                .collect();
            WriteCase::Write {
                copies,
                change: FileChange::New {
                    path: file.clone(),
                    text,
                },
                lines: changed,
            }
        }
        _ => WriteCase::Wait,
    }
}

/// Each case but `Wait` and `TakeFirst` leaves its own mark in the plan, so
/// [`conclude_write`] can see that it decides the same case.
fn write_plan(case: &WriteCase<'_>, facts: &Facts<'_>) -> Plan {
    let mut plan = nothing(facts);
    match case {
        WriteCase::Write { change, copies, .. } => {
            plan.copies = copies.clone();
            plan.act = Act::File(change.clone());
        }
        WriteCase::Settle(shown) => {
            plan.marks.base = Some(Base::Known {
                text: shown.text.clone(),
                stamp: Some(shown.stamp),
            });
        }
        WriteCase::Refuse(cause) => {
            plan.marks.refusal = Some(Refusal {
                cause: cause.clone(),
                saw: shown(facts.disk).map(|s| TextHash::of(&s.text)),
                page: facts.record.and_then(|r| page_hash(facts, &r.file)),
            });
        }
        WriteCase::NoPageAt(file, reason) => {
            plan.marks.refusal = Some(Refusal {
                cause: Cause::NoPage(reason.clone()),
                saw: shown(facts.disk).map(|s| TextHash::of(&s.text)),
                page: page_hash(facts, file),
            });
        }
        WriteCase::Wait | WriteCase::TakeFirst => {}
    }
    plan
}

/// The record that is saved before the first step on the disk. The row of
/// [`slot_row`] goes into the same save (`OneSave`).
pub(crate) fn opened(plan: &Plan, facts: &Facts<'_>, slot: SlotName) -> FileRecord {
    let WriteCase::Write { change, lines, .. } = write_case_with(facts, true) else {
        unreachable!("only a write opens a write")
    };
    let Act::File(planned) = &plan.act else {
        unreachable!("only a plan with a file change opens a write")
    };
    assert_eq!(&change, planned, "the plan and the facts disagree");
    let open = OpenWrite {
        change: change.clone(),
        lines,
        slot,
    };
    let version_before = facts.record.and_then(|r| r.store.clone());
    FileRecord {
        open_write: Some(open),
        store: match store_page(facts.view) {
            // This version lacks the page, which would then count as deleted.
            StorePage::Absent => version_before,
            // The store saved this version before: an older one at a start
            // lacks words of the open write.
            _ => planted_faults::fault!(
                "holon-file-sync::f31-the-open-write-has-no-version-of-the-store",
                Some(facts.view.version.clone()),
                version_before
            ),
        },
        ..record_of_write(change.path(), facts)
    }
}

fn new_record(file: &FileKey, page: PageId) -> FileRecord {
    FileRecord {
        file: file.clone(),
        page,
        base: Base::None,
        store: None,
        format: None,
        being_taken_in: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        waits: Vec::new(),
        owes: BTreeSet::new(),
    }
}

/// The record of the file that a write changes; a new one for a page without
/// a file.
fn record_of_write(file: &FileKey, facts: &Facts<'_>) -> FileRecord {
    if let Some(r) = facts.record {
        return r.clone();
    }
    let page = match store_page(facts.view) {
        StorePage::Here { blocks, .. } => blocks[0].block.id.clone(),
        _ => unreachable!("a write has its page"),
    };
    FileRecord {
        store: planted_faults::fault!(
            "holon-file-sync::a-first-write-that-gets-no-slot-names-a-version-of-the-store",
            None,
            Some(facts.view.version.clone())
        ),
        format: Some(facts.format.version()),
        ..new_record(file, page)
    }
}

/// The end of a write that the disk refused before the open write was saved.
pub(crate) fn not_opened(plan: &Plan, facts: &Facts<'_>, reason: Reason) -> After {
    let Act::File(change) = &plan.act else {
        unreachable!("only a plan with a file change opens a write")
    };
    let record = record_of_write(change.path(), facts);
    After {
        changes: vec![RecordChange::Record(Arc::new(FileRecord {
            refusal: Some(disk_refuses(reason, facts, &record.file)),
            ..record
        }))],
        ..After::default()
    }
}

fn disk_refuses(reason: Reason, facts: &Facts<'_>, file: &FileKey) -> Refusal {
    Refusal {
        cause: Cause::DiskRefuses(reason),
        saw: None,
        page: page_hash(facts, file),
    }
}

/// The row of the slot that the open write of the record fills: its old and
/// decided text is the expected one. `None` for a new file: nothing comes off.
pub(crate) fn slot_row(
    opened: &FileRecord,
    came_off: WallTime,
    was_page_for: Duration,
) -> Option<SlotRow> {
    let open = opened.open_write.as_ref()?;
    let expect = match &open.change {
        FileChange::Exchange { expect, .. } => expect,
        FileChange::New { .. } => return None,
        FileChange::Remove { .. } => todo!("r2: an open Remove"),
    };
    let is_base = known_text(&opened.base).as_ref() == Some(&expect.text);
    Some(SlotRow {
        name: open.slot.clone(),
        page: opened.page.clone(),
        file: opened.file.clone(),
        old: Base::Known {
            text: expect.text.clone(),
            stamp: Some(expect.stamp),
        },
        new_ids: if is_base {
            opened.new_ids.clone()
        } else {
            Vec::new()
        },
        decided: (expect.stamp, TextHash::of(&expect.text)),
        came_off,
        changed: None,
        store: None,
        was_page_for,
    })
}

/// `facts.record` is the record with the open write; the view is the one of
/// [`decide`].
fn conclude_write(case: &WriteCase<'_>, plan: Plan, end: ActEnd, facts: &Facts<'_>) -> After {
    // The copies are saved, and the record holds the open write of this plan
    // now, so the text of an earlier one is not in the facts any more.
    let again = Plan {
        copies: plan.copies.clone(),
        ..write_plan(case, facts)
    };
    assert_eq!(
        again, plan,
        "conclude of a write must have the facts of its decide"
    );
    let record = |r: FileRecord| After {
        changes: vec![RecordChange::Record(Arc::new(r))],
        store: None,
        seen: Vec::new(),
    };
    match (case, end) {
        (WriteCase::Wait, _) => After::default(),
        (WriteCase::TakeFirst, _) => {
            let r = facts
                .record
                .expect("only a file with a record is taken in first");
            record(FileRecord {
                being_taken_in: Some(TakenText::NotKnown),
                // The refused state of the page would hold back the take-in.
                refusal: None,
                ..r.clone()
            })
        }
        (WriteCase::Refuse(_), _) => facts.record.map_or_else(After::default, |r| {
            record(FileRecord {
                refusal: plan.marks.refusal,
                ..r.clone()
            })
        }),
        (WriteCase::NoPageAt(file, _), _) => record(FileRecord {
            refusal: plan.marks.refusal,
            // No text of the file was compared with this store.
            store: None,
            format: None,
            ..record_of_write(file, facts)
        }),
        (WriteCase::Settle(_), _) => {
            let r = facts.record.expect("only a file with a record is settled");
            record(FileRecord {
                base: plan.marks.base.expect("a settled plan has its base"),
                store: Some(facts.view.version.clone()),
                format: Some(facts.format.version()),
                being_taken_in: None,
                new_ids: Vec::new(),
                refusal: None,
                ..r.clone()
            })
        }
        (WriteCase::Write { .. }, ActEnd::File(end)) => {
            let r = facts.record.expect("the open write is in the record");
            assert!(r.open_write.is_some(), "the record holds the open write");
            let Act::File(change) = &plan.act else {
                unreachable!("a write plan changes a file")
            };
            let new = match change {
                FileChange::New { text, .. } | FileChange::Exchange { text, .. } => text,
                FileChange::Remove { .. } => todo!("r2: removal of a file"),
            };
            let closed = || FileRecord {
                open_write: None,
                ..r.clone()
            };
            let absent = matches!(store_page(facts.view), StorePage::Absent);
            // A file that was absent before this write stays owed: without the
            // open write its absence would delete the page.
            let not_done = || match (change, &r.base) {
                (FileChange::New { .. }, Base::Known { .. }) => r.clone(),
                _ if absent => r.clone(),
                _ => closed(),
            };
            match end {
                FileEnd::Changed { now, .. } => {
                    let done = match &now {
                        Some(DiskSeen::Text(s)) => planted_faults::fault!(
                            "holon-file-sync::f5-holons-text-becomes-the-base-without-a-read-back",
                            (*s.text == **new).then_some(s),
                            Some(s)
                        ),
                        _ => None,
                    };
                    let unseen = planted_faults::fault!(
                        "holon-file-sync::f60-the-write-is-done-although-now-is-open",
                        false,
                        now.is_none()
                    );
                    match done.map(|s| s.stamp) {
                        stamp if stamp.is_some() || unseen => {
                            let done = FileRecord {
                                base: Base::Known {
                                    text: new.clone(),
                                    stamp,
                                },
                                new_ids: Vec::new(),
                                refusal: None,
                                ..closed()
                            };
                            record(if absent {
                                // The store gets the page from the file next.
                                FileRecord {
                                    being_taken_in: Some(TakenText::NotKnown),
                                    ..done
                                }
                            } else {
                                FileRecord {
                                    store: Some(facts.view.version.clone()),
                                    format: Some(facts.format.version()),
                                    being_taken_in: None,
                                    ..done
                                }
                            })
                        }
                        _ => After::default(),
                    }
                }
                FileEnd::NotNew => record(not_done()),
                FileEnd::NotStarted(Failure::Now(_)) => record(planted_faults::fault!(
                    "holon-file-sync::f8-a-write-that-failed-is-not-owed-any-more",
                    not_done(),
                    FileRecord {
                        base: Base::Known {
                            text: new.clone(),
                            stamp: None,
                        },
                        ..closed()
                    }
                )),
                FileEnd::NotStarted(Failure::Never(reason)) => record(FileRecord {
                    refusal: Some(disk_refuses(reason, facts, &r.file)),
                    ..not_done()
                }),
                FileEnd::NotKnown(_) => After::default(),
            }
        }
        (WriteCase::Write { .. }, end) => unreachable!("a write ended as {end:?}"),
    }
}
