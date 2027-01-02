//! Drives the real core: `step`, `carry_out` and the ports of the world, with
//! every port call ended by the test in an order it chooses.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::Value;
use holon_file_sync::Effect;
use holon_file_sync::Event;
use holon_file_sync::FileSync;
use holon_file_sync::Now;
use holon_file_sync::Ports;
use holon_file_sync::carry_out;
use holon_file_sync::decide::Asked;
use holon_file_sync::decide::Job;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::net::EffectId;
use holon_file_sync::net::Work;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Answer;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::FileRecord;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::Owed;
use holon_file_sync::record::RecordChange;
use holon_file_sync::run::Ended;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::EndNotKnown;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::StoreRefusal;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::ChangeNo;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::PageId;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;

use super::calls::Call;
use super::calls::Hub;
use super::calls::Kind;
use super::calls::Reply;
use super::disk::Fault;
use super::disk::SimDisk;
use super::disk::Stage;
use super::editors::page_lines;
use super::format::OutlineLine;
use super::format::Unshown;
use super::format::has_id;
use super::format::is_bad;
use super::format::line_values;
use super::format::read_outline;
use super::format::unshown_values;
use super::oracle::words_in;
use super::page_deleted::Left;
use super::page_deleted::RemovalSeen;
use super::records::SimRecords;
use super::second::Second;
use super::sides::Rows;
use super::store::Damage;
use super::store::SimStore;
use super::store::Told;
use super::unsaved::Unsaved;

/// What happened outside and was not told to the core yet.
#[derive(Debug, Clone, PartialEq)]
pub enum Outside {
    Touched(FileKey),
    Store(Told),
    WatchLost,
    FeedRestarted,
}

impl Outside {
    fn event(&self, store: &SimStore) -> Event {
        match self {
            Outside::Touched(file) => Event::FileTouched(file.clone()),
            Outside::Store(told) => store.heard(told),
            Outside::WatchLost => Event::WatchLost,
            Outside::FeedRestarted => Event::FeedRestarted {
                pages: store.mem.pages(),
            },
        }
    }
}

/// How often each thing came up, over the whole run.
#[derive(Debug, Clone, Default)]
pub struct Counts(pub BTreeMap<String, u64>);

impl Counts {
    pub fn add(&mut self, what: impl Into<String>) {
        *self.0.entry(what.into()).or_default() += 1;
    }

    pub fn get(&self, what: &str) -> u64 {
        self.0.get(what).copied().unwrap_or(0)
    }
}

type Running<'a> = Pin<Box<dyn Future<Output = Ended> + Send + 'a>>;

/// A step budget against a loop that never ends; no clock.
const STEP_GUARD: usize = 1_500;

/// The longest awake time to a rest, whatever failed before. The slow listing
/// comes several times in it.
const LONGEST_REST: Duration = Duration::from_secs(3600);

pub const NEW_EMPTY_PAGE: &str = "an empty file without a record is a new page, the case ends";

/// How long the shell waits for a core that was told to stop.
const STOP_LIMIT: Duration = Duration::from_secs(10);

/// How long a rest waits for a core with a call that hangs, before the world
/// ends that call or the process.
const HANG_LIMIT: Duration = Duration::from_secs(60);

/// The text of a take-in whose end nobody knows.
#[derive(Debug, Clone, PartialEq)]
pub enum Doubt {
    Known(String),
    /// Two such take-ins read two texts.
    NotKnown,
}

impl Doubt {
    pub fn of_another(&self, read: Option<&String>) -> bool {
        !matches!(self, Doubt::Known(text) if Some(text) == read)
    }
}

/// The last save of a program into the page, when a write of Holon was open.
pub struct SaveUnderWrite {
    write: u64,
    inode: u64,
    /// The lines of the text of this write that the save lacks.
    pub lacks: BTreeSet<EntityUri>,
    /// This write put the file of the save into its slot, so the save is one
    /// into a slot: it deletes no line.
    pub came_off: bool,
}

/// The lines whose written id stands more than once in the text, each with
/// this id and its text: all but one of them become new lines.
fn written_twice(lines: &[OutlineLine]) -> impl Iterator<Item = (EntityUri, String)> {
    lines.iter().filter_map(|line| {
        let id = line.id.as_ref()?;
        let same = lines.iter().filter(|l| l.id.as_ref() == Some(id)).count();
        (same > 1).then(|| (EntityUri::block(id), line.text.to_string()))
    })
}

/// The line `id` came from a line that `twice` has, and did not keep its id.
fn new_of_twice(twice: &BTreeSet<(EntityUri, String)>, id: &EntityUri, text: &str) -> bool {
    twice.iter().any(|(old, t)| t == text && old != id)
}

/// The new lines of a text whose take-in had saved its mark at a crash.
#[derive(Debug, Default)]
pub struct MarkedNew {
    /// The version of the store that the record with the mark names.
    record: Option<StoreVersion>,
    /// The texts of the lines without an id.
    texts: BTreeSet<String>,
    /// The lines that share their written id, with this id.
    twice: BTreeSet<(EntityUri, String)>,
    /// The version that the take-in after the crash saw last before its Apply
    /// landed.
    seen: Option<StoreVersion>,
    landed: bool,
}

impl MarkedNew {
    pub fn of(record: Option<StoreVersion>, lines: &[OutlineLine]) -> Self {
        let new = lines.iter().filter(|l| l.id.is_none());
        Self {
            record,
            texts: new.map(|l| l.text.to_string()).collect(),
            twice: written_twice(lines).collect(),
            ..Self::default()
        }
    }

    fn sees(&mut self, version: StoreVersion) {
        if !self.landed {
            self.seen = Some(version);
        }
    }

    /// Whether the store can have lost this line by a deletion: it changed
    /// after the record. None: the line is not a new one of the text.
    fn unsure(&self, id: &EntityUri, text: &str) -> Option<bool> {
        let new = self.texts.contains(text) || new_of_twice(&self.twice, id, text);
        new.then(|| self.seen.is_some() && self.seen != self.record)
    }
}

#[test]
fn a_new_line_of_a_marked_text_can_be_a_deleted_one_only_in_a_changed_store() {
    let version = |v: &str| Some(StoreVersion(v.into()));
    let text = "#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- w2\n- w3 <<l1>>\n";
    let lines = read_outline(text).unwrap().lines;
    let (old, new) = (EntityUri::block("l1"), EntityUri::block("n"));
    for (what, record, seen, landed_then, unsure) in [
        ("the same", "1=1", vec!["1=1"], None, false),
        ("no take-in yet", "1=1", vec![], None, false),
        ("changed", "1=1", vec!["1=2"], None, true),
        (
            "changed by another device",
            "1=1",
            vec!["1=1,2=1"],
            None,
            true,
        ),
        ("an older store", "1=2", vec!["1=1"], None, true),
        (
            "changed before the second look",
            "1=1",
            vec!["1=1", "1=2"],
            None,
            true,
        ),
        (
            "changed by the Apply itself",
            "1=1",
            vec!["1=1"],
            Some("1=2"),
            false,
        ),
        (
            "landed on a changed store",
            "1=1",
            vec!["1=2"],
            Some("1=3"),
            true,
        ),
    ] {
        let mut marked = MarkedNew::of(version(record), &lines);
        for seen in seen {
            marked.sees(version(seen).unwrap());
        }
        if let Some(after) = landed_then {
            marked.landed = true;
            marked.sees(version(after).unwrap());
        }
        for (id, text, is_new) in [
            (&new, "w2", true),
            (&new, "w3", true),
            (&old, "w1", false),
            (&new, "w4", false),
        ] {
            let expected = is_new.then_some(unsure);
            assert_eq!(marked.unsure(id, text), expected, "{what}: {text} of {id}");
        }
    }
    let mut without = MarkedNew::of(None, &lines);
    without.sees(version("1=1").unwrap());
    assert_eq!(without.unsure(&new, "w2"), Some(true), "no known version");
}

#[test]
fn only_a_line_without_the_written_id_is_new_when_the_id_stands_twice() {
    let ids = ["", " <<a>>", " <<b>>"];
    for form in 0..27 {
        let written = [form / 9, form / 3 % 3, form % 3].map(|i| ids[i]);
        let [a, b, c] = written;
        let text = format!("#+ID: p1\n#+TITLE: page\n- w1{a}\n- w2{b}\n- w3{c}\n");
        let twice: BTreeSet<_> = written_twice(&read_outline(&text).unwrap().lines).collect();
        for (at, of) in written.into_iter().enumerate() {
            let shared = !of.is_empty() && written.iter().filter(|w| **w == of).count() > 1;
            for noted in ["a", "b", "fresh"] {
                assert_eq!(
                    new_of_twice(&twice, &EntityUri::block(noted), &format!("w{}", at + 1)),
                    shared && of != format!(" <<{noted}>>"),
                    "line {at} of {text}, the notice is about {noted}"
                );
            }
        }
    }
}

/// The hidden values of the lines that a change of the store by an answer
/// took away, when the answer is AcceptRemoval.
fn removal_accepted(
    choice: Option<Choice>,
    hidden: BTreeMap<EntityUri, Value>,
    now: &Rows,
) -> BTreeMap<EntityUri, String> {
    let accepts = matches!(choice, Some(Choice::AcceptRemoval));
    let gone = hidden.into_iter().filter(|(id, _)| accepts && !now.has(id));
    gone.filter_map(|(id, value)| Some((id, value.as_string()?.to_string())))
        .collect()
}

/// Program 2 empties the page; at rest l1 and l2 stand without their hidden
/// values. Only a line that the page lacked when an answer AcceptRemoval took
/// effect may lose its value: not with another answer, not where the answer
/// left the lines in the store, not for a line that the page still had.
#[test]
fn a_hidden_value_goes_only_with_a_line_whose_removal_the_person_accepted() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    let mut store = SimStore::default();
    let page_block = holon_api::Block::new_text(page.clone(), super::format::root(), "page");
    store.mem.blocks.insert(page.clone(), page_block);
    let lines = ["l1", "l2"].map(EntityUri::block);
    for (id, word) in lines.iter().zip(["w1", "w2"]) {
        let block = holon_api::Block::new_text(id.clone(), page.clone(), word);
        store.mem.blocks.insert(id.clone(), block);
    }
    store.mem.children.insert(page.clone(), lines.to_vec());
    store
        .mem
        .children
        .insert(super::format::root(), vec![page.clone()]);
    let before = BTreeMap::from([
        (lines[0].clone(), Value::String("w4".into())),
        (lines[1].clone(), Value::String("w6".into())),
    ]);
    for (choice, left, ok) in [
        (Choice::AcceptRemoval, "", true),
        (Choice::RewriteFromStore, "", false),
        (Choice::AcceptRemoval, "- w1 <<l1>>\n- w2 <<l2>>\n", false),
        (Choice::AcceptRemoval, "- w2 <<l2>>\n", false),
    ] {
        let now = Rows::of_text(&text(left), &page).unwrap();
        let accepted = removal_accepted(Some(choice), before.clone(), &now);
        let gone = accepted.keys().cloned().collect();
        let found = super::oracle::check_hidden_kept(&before, &store, &page, &gone);
        assert_eq!(found.is_ok(), ok, "{choice:?}, left {left:?}: {found:?}");
    }
}

/// The last write of the page that landed.
pub struct Landed {
    /// The page as the write left it.
    pub page: String,
    /// The slot with the old text.
    pub slot: String,
    /// The process that wrote it lives and its look after the write did not
    /// fail, or a later read saw the page.
    pub known: bool,
}

/// What the world saw of one take-in that runs.
struct TakeInSeen {
    effect: EffectId,
    calls: BTreeSet<u64>,
    /// The text that it read last.
    read: Option<String>,
    /// None of its calls had a fault.
    clean: bool,
    /// Awake time at its start.
    start: Duration,
    /// It began an Apply.
    applied: bool,
    /// One of them landed, a Stale one changes nothing.
    landed: bool,
    /// It saw the page damaged before an Apply, so it changed nothing.
    met_damage: bool,
    /// The folder of the vault was gone while it ran.
    folder_gone: bool,
}

pub const READ_BACK_DIFFERS: &str = "a read-back that differs from the written text";

fn reads_back_another_text(change: &FileChange, end: &FileEnd) -> bool {
    match (change, end) {
        (
            FileChange::New { text, .. } | FileChange::Exchange { text, .. },
            FileEnd::Changed { now: Some(now), .. },
        ) => !matches!(now, DiskSeen::Text(shown) if shown.text == *text),
        _ => false,
    }
}

pub const HIDDEN_BACK: &str = "a hidden value came back with its line";

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// The hidden value of a line that the core deleted.
#[derive(Debug)]
pub struct HiddenAway {
    value: Value,
    at: WallTime,
    /// The line is live again, in a store that no crash took back.
    back: bool,
}

/// What the jobs and Holon did since the last rest.
#[derive(Debug, Default)]
pub struct SinceRest {
    /// The hidden values of the lines that an answer AcceptRemoval took away:
    /// the person agreed that they go.
    pub hidden_accepted: BTreeMap<EntityUri, String>,
    /// The lines that such an answer took away.
    pub removal_accepted: BTreeSet<EntityUri>,
    /// Lines that Holon deleted after their note of a take-in without a known
    /// end.
    pub noted_then_deleted: BTreeSet<EntityUri>,
    /// Lines that Holon deleted again after their note, see [`noted_as_back`].
    pub noted_then_deleted_again: BTreeSet<EntityUri>,
    /// Lines that Holon deleted while a true notice said that they are back or
    /// that Holon's text stands.
    pub told_then_deleted: BTreeSet<EntityUri>,
    /// For each time that Holon let the page go because its file went: the
    /// values that no file showed.
    pub went_unshown: Vec<BTreeSet<Unshown>>,
}

fn has_life_note(line: &EntityUri, notices: &[Notice]) -> bool {
    notices
        .iter()
        .any(|n| n.what == What::Overruled(Overruled::Life) && n.about == About::Line(line.clone()))
}

pub fn tells_the_line_stands(n: &Notice, line: &EntityUri) -> bool {
    n.about == About::Line(line.clone())
        && matches!(n.what, What::PutBack | What::Overruled(Overruled::OldText))
}

/// Holon had deleted `line` before, and the note that it came back is there.
/// The note was true, and it stays until the person closes it.
fn noted_as_back(line: &EntityUri, deleted: &BTreeSet<EntityUri>, notices: &[Notice]) -> bool {
    deleted.contains(line) && has_life_note(line, notices)
}

/// The note that `line` came back is there, and a take-in without a known end
/// had the line.
fn noted_as_new(
    line: &EntityUri,
    content: &str,
    failed: (&BTreeSet<String>, &BTreeSet<EntityUri>),
    notices: &[Notice],
) -> bool {
    (failed.0.contains(content) || failed.1.contains(line)) && has_life_note(line, notices)
}

#[test]
fn a_note_stands_after_a_deletion_only_when_it_told_that_the_same_line_came_back() {
    let line = EntityUri::block("l1");
    let about = |line: &EntityUri, what| Notice {
        about: About::Line(line.clone()),
        what,
        question: None,
    };
    let life = || What::Overruled(Overruled::Life);
    let other = EntityUri::block("l2");
    let (deleted, others) = (
        BTreeSet::from([line.clone()]),
        BTreeSet::from([other.clone()]),
    );
    assert!(noted_as_back(&line, &deleted, &[about(&line, life())]));
    // This is the first deletion of the line: the note told no return.
    assert!(!noted_as_back(&line, &others, &[about(&line, life())]));
    // The note comes only after the deletion, is about another line, or tells
    // something else.
    assert!(!noted_as_back(&line, &deleted, &[]));
    assert!(!noted_as_back(&line, &deleted, &[about(&other, life())]));
    assert!(!noted_as_back(
        &line,
        &deleted,
        &[about(&line, What::PutBack)]
    ));
}

#[test]
fn a_note_counts_as_known_only_before_the_deletion_and_after_a_failed_take_in() {
    let line = EntityUri::block("l3");
    let note = |line: &EntityUri| Notice {
        about: About::Line(line.clone()),
        what: What::Overruled(Overruled::Life),
        question: None,
    };
    let (texts, ids) = (
        BTreeSet::from(["w3".to_string()]),
        BTreeSet::from([line.clone()]),
    );
    let (no_text, no_id) = (BTreeSet::new(), BTreeSet::new());
    let there = [note(&line)];
    assert!(noted_as_new(&line, "w3", (&texts, &no_id), &there));
    assert!(noted_as_new(&line, "w4", (&no_text, &ids), &there));
    // Each take-in had a known end.
    assert!(!noted_as_new(&line, "w3", (&no_text, &no_id), &there));
    // The note is not there yet, or it is about another line.
    assert!(!noted_as_new(&line, "w3", (&texts, &ids), &[]));
    let other = [note(&EntityUri::block("l1"))];
    assert!(!noted_as_new(&line, "w3", (&texts, &ids), &other));
}

pub struct World<'a> {
    pub ports: Ports<'a>,
    pub hub: Hub,
    pub disk: SimDisk,
    pub store: SimStore,
    pub records: SimRecords,
    pub core: Option<FileSync>,
    running: Vec<(EffectId, bool, Running<'a>)>,
    /// The take-ins that run.
    take_ins: Vec<TakeInSeen>,
    /// The text that a take-in had read when its Apply ended Done, until a
    /// record without a mark is saved. The core saves it after the job ended.
    apply_landed: Option<String>,
    pub after_apply: super::unknown_end::AfterApply,
    /// Since the start: a take-in of the page ended well.
    pub first_taken: bool,
    /// How often each slot was looked at or read.
    pub slot_looks: BTreeMap<String, u64>,
    /// When [`World::pass_slow`] saw a slow call first.
    slow_since: BTreeMap<u64, Duration>,
    /// Since when each save waits for an older one of the same store.
    waits_since: BTreeMap<u64, Duration>,
    /// A save that waits so long ends with an error.
    pub wait_limit: Option<Duration>,
    /// For each change of the store by a take-in since the last rest, before
    /// one of them ended well: the text it read, and the lines of the page
    /// then.
    pub early: Vec<(String, Vec<StoredBlock>)>,
    /// The text of a take-in whose end nobody knows, until the next one that
    /// ends well.
    pub in_doubt: Option<Doubt>,
    /// The lines that a take-in made, each with the number of the start it ran
    /// in.
    pub made: BTreeMap<EntityUri, u64>,
    /// What the mark in the saved record names. A stop brings the doubt back.
    marked: Option<Doubt>,
    /// The take-in after such a one read another text.
    pub doubt_used: bool,
    /// Two take-ins had no known end before the one that ended the doubt.
    pub two_in_doubt: bool,
    /// The take-in whose mark made the doubt [`Doubt::NotKnown`].
    second_in_doubt: Option<EffectId>,
    /// Lines that Holon brought back while such a take-in had deleted them,
    /// with the take-in that ran then.
    pub deleted_again: Vec<(EntityUri, Option<EffectId>)>,
    /// Lines without an id in the file that such a take-in had made and Holon
    /// deleted, with the take-in that ran then.
    pub pasted_deleted: Vec<(EntityUri, Option<EffectId>)>,
    /// A stop left only the mark of a file without a record, and no take-in
    /// began since then: nobody knows which lines the last one made.
    mark_forgotten: bool,
    pub inbox: Vec<Outside>,
    pub now: Now,
    pub counts: Counts,
    /// Jobs (without `TakeSlot`) since the last call of
    /// [`World::count_jobs_from_here`].
    pub jobs: u64,
    pub starts: u64,
    /// A start found a record or a page without a file.
    pub loaded_records: bool,
    /// The one file of the world.
    pub file: FileKey,
    /// Writes on a disk without an exchange of names that are half done.
    stages: BTreeMap<u64, Stage>,
    /// Calls that did their work and whose end does not come, with that end.
    pub hung: Vec<(u64, Reply)>,
    stale_run: u64,
    pub max_stale_run: u64,
    /// Since the start: the file was read with a text.
    read_since_start: bool,
    /// The file must be read before it is written (a start on an older store).
    pub read_first: bool,
    /// The last text of the file that a take-in read: it owes its rows.
    pub taken_in: Option<String>,
    /// The last text whose rows a follow took.
    pub followed: Option<String>,
    /// The text of the last take-in with a shown value whose Apply can have
    /// landed ([`owed_after`]), and this call. A follow that starts after it
    /// takes the rows of this text or of a later one; until then they are owed.
    pub rows_owed: Option<(u64, String)>,
    /// The last text of the file that the core was told, by a read or by the
    /// end of a write.
    pub known_text: String,
    /// The texts that the saved record can have as its base: the last one that
    /// was taken in or written, and before it the ones since the last save of
    /// the records.
    bases: Vec<String>,
    /// The text of a write that may be in the file, until the core is told so.
    not_told: Option<String>,
    /// The text of a write whose end hangs and that came into the file.
    hung_write: Option<String>,
    /// The process ended before the last base was saved.
    base_in_doubt: bool,
    /// The base of the record of the page that the last start read.
    start_base: Option<String>,
    /// The process ended after the last new base.
    ended_after_base: bool,
    /// Since the start: a listing of the vault ended.
    pub listed: bool,
    /// The vault came back, and no listing ended good since.
    pub back_unlisted: bool,
    /// A program took the file away and makes it again.
    pub half_saved: bool,
    /// At a rest the page file was empty and had no record: nobody writes it
    /// again, so it is a new page, and this world knows no other page. Or the
    /// file is of a new page at the path of one that Holon deleted.
    pub new_empty_page: bool,
    /// Saves of the records that failed because the vault folder was gone.
    pub saves_without_folder: u64,
    /// Broken rules that the world saw while it ended calls.
    pub violations: Vec<String>,
    /// What happened, one line for each event, for the text of a red case.
    pub trace: Vec<String>,
    /// Calls held aside by [`Fault::Late`], to be ended later.
    pub parked: Vec<u64>,
    /// The answers whose job runs, and how many ended without a failed read or
    /// kept copy.
    answer_jobs: Vec<EffectId>,
    /// The answer of each job that runs and that no call has failed.
    answer_work: BTreeMap<EffectId, (Asked, Answer)>,
    /// The different answers whose job did not end well yet: each one has a job
    /// of its own.
    pub answers_waiting: Vec<(Asked, Answer)>,
    /// The calls of these jobs.
    answer_calls: BTreeMap<u64, EffectId>,
    pub answers_ended: u64,
    /// The last answer failed at a save of its record that landed.
    pub answer_in_doubt: bool,
    /// The core read a text of the file that names the page, or wrote one, or
    /// found a record of it at the first start.
    pub linked: bool,
    /// A program saved the page after the last text on which a removal of its
    /// file was decided.
    pub saved_since_removal: bool,
    /// The path is free because Holon deleted the page: by its removal, or the
    /// record ended with the page and the file both gone.
    pub free_by_holon: bool,
    /// A person deleted the file of the page that Holon deleted, and nothing is
    /// at its path since then.
    pub file_deleted: bool,
    /// When a person deleted the file last, not before this start.
    pub file_went_at: Duration,
    /// What the jobs did about that file: each does one thing once.
    pub gone_file_jobs: BTreeSet<&'static str>,
    /// A view showed the core that Holon deleted the page.
    pub deletion_seen: bool,
    /// The process ended after such a view and before a record had the removal.
    pub sight_lost: bool,
    /// A removal took the file off since Holon deleted the page.
    pub removal_ran: bool,
    pub removal: RemovalSeen,
    /// The last ones in the trace.
    traced: Vec<Notice>,
    pub since_rest: SinceRest,
    pub hidden_away: BTreeMap<EntityUri, HiddenAway>,
    file_texts: super::bases::Bases,
    pub came: super::came::Came,
    slot_work: BTreeMap<EffectId, BTreeSet<u64>>,
    /// The words of each text that a read gave to the core, also of a slot and
    /// of a page cut in a letter.
    pub all_reads: BTreeSet<String>,
    /// The texts that the core read since a start that found the page deleted,
    /// while it stayed deleted.
    pub start_read: Option<BTreeSet<TextHash>>,
    /// The text of each read of the page that the core got, in order.
    pub page_read_texts: Vec<TextHash>,
    /// The words of each slot text that a read gave to the core.
    pub slot_reads: BTreeSet<String>,
    /// The texts whose kept copy the disk did not write.
    pub keep_failed: BTreeSet<String>,
    /// When each kept copy was kept last, as the core of now knows it.
    pub kept_last: BTreeMap<String, WallTime>,
    /// How often the core got the text of the page, from a read or a write.
    pub page_looks: u64,
    /// Lines that Holon brought back as the last sync has them, with their
    /// words and text, while a removal of a program stays their excuse.
    pub as_synced: BTreeMap<EntityUri, (BTreeSet<String>, String)>,
    /// The words of such lines that a write without the line took into the
    /// file: their excuse ends.
    pub synced_ended: BTreeSet<String>,
    /// The words of the copies that the core made while the page in Holon had a
    /// text that the format refuses, since the last rest.
    pub kept_beside_bad: BTreeSet<String>,
    /// For each open write and listing: when it started, and the words that a
    /// save of the store that ended before it had.
    opened: BTreeMap<u64, (Duration, BTreeSet<String>)>,
    /// The core saw that the page is damaged; the last call that was open then.
    damage_seen: Option<u64>,
    /// The words that the saves of the store had that ended well.
    ever_saved: BTreeSet<String>,
    /// How often the base of the core changed.
    pub new_bases: u64,
    /// The text of the last save on the page, when it was the last sync of a
    /// deleted page whose record stood.
    pub last_sync_saved: Option<String>,
    /// The last sync that found or left a file, with the ids of its write. A
    /// removal is a sync without a text.
    last_page_sync: String,
    /// Lines that Holon had deleted, in a text whose Apply ended without a
    /// known end.
    pub failed_back: BTreeSet<EntityUri>,
    /// Every line that Holon deleted in this case; a store that goes back
    /// forgets its deletions.
    pub holon_deleted: BTreeSet<EntityUri>,
    /// The texts of the lines without an id in such a text.
    pub failed_new: BTreeSet<String>,
    /// The lines of such a text that share their written id, with this id.
    pub failed_twice: BTreeSet<(EntityUri, String)>,
    /// The lines of these texts that Holon changed later.
    pub failed_new_ids: BTreeSet<EntityUri>,
    /// The texts with a saved mark at the crashes since the last rest.
    pub marked_new: Vec<MarkedNew>,
    /// The take-ins that ended after their Apply without a saved record.
    pub unsaved: Unsaved,
    /// All lines with an id in such a text.
    pub failed_lines: BTreeSet<EntityUri>,
    /// The saved record has the mark of a take-in.
    mark_saved: bool,
    /// A record that links the file to the page was saved at some time.
    pub recorded: bool,
    pub write_not_read: super::ends::WriteNotRead,
    pub landed: Option<Landed>,
    pub save_under_write: Option<SaveUnderWrite>,
    /// The words of the last landed write whose end a saved record has.
    pub recorded_words: BTreeSet<String>,
    /// The words of the write that the saved record had open at the last
    /// start, until the page has a new base.
    pub open_at_start: BTreeSet<String>,
    /// An apply landed, and no view came since.
    after_done: bool,
    /// An `apply_decided` ended without a store change since the last rest.
    decided_none: bool,
    second: Option<Second>,
}

impl<'a> World<'a> {
    /// The page in Holon has a text that the format refuses.
    fn page_refused(&self, page: &PageId) -> bool {
        let lines = page_lines(&self.store, page);
        lines.iter().any(|l| is_bad(&l.block.content))
    }

    /// `store.mem` is the store of the vault; it is on the disk at the first
    /// start.
    pub fn new(
        ports: Ports<'a>,
        hub: Hub,
        disk: SimDisk,
        mut store: SimStore,
        file: FileKey,
    ) -> Self {
        store.saved = store.mem.clone();
        World {
            ports,
            hub,
            disk,
            store,
            records: SimRecords::default(),
            core: None,
            running: Vec::new(),
            take_ins: Vec::new(),
            apply_landed: None,
            after_apply: Default::default(),
            first_taken: false,
            slot_looks: BTreeMap::new(),
            slow_since: BTreeMap::new(),
            waits_since: BTreeMap::new(),
            wait_limit: None,
            early: Vec::new(),
            in_doubt: None,
            made: BTreeMap::new(),
            marked: None,
            doubt_used: false,
            two_in_doubt: false,
            second_in_doubt: None,
            deleted_again: Vec::new(),
            pasted_deleted: Vec::new(),
            mark_forgotten: false,
            inbox: Vec::new(),
            now: Now {
                awake: Duration::ZERO,
                wall: WallTime(super::disk::WALL_START_MS),
            },
            counts: Counts::default(),
            jobs: 0,
            starts: 0,
            loaded_records: false,
            file,
            stages: BTreeMap::new(),
            hung: Vec::new(),
            stale_run: 0,
            max_stale_run: 0,
            read_since_start: false,
            read_first: false,
            taken_in: None,
            followed: None,
            rows_owed: None,
            known_text: String::new(),
            bases: Vec::new(),
            not_told: None,
            hung_write: None,
            answer_jobs: Vec::new(),
            answer_work: BTreeMap::new(),
            answers_waiting: Vec::new(),
            answer_calls: BTreeMap::new(),
            answers_ended: 0,
            answer_in_doubt: false,
            linked: false,
            saved_since_removal: false,
            free_by_holon: false,
            file_deleted: false,
            file_went_at: Duration::ZERO,
            gone_file_jobs: BTreeSet::new(),
            deletion_seen: false,
            sight_lost: false,
            removal_ran: false,
            removal: RemovalSeen::default(),
            traced: Vec::new(),
            since_rest: SinceRest::default(),
            hidden_away: BTreeMap::new(),
            file_texts: Default::default(),
            came: Default::default(),
            slot_work: BTreeMap::new(),
            all_reads: BTreeSet::new(),
            start_read: None,
            page_read_texts: Vec::new(),
            slot_reads: BTreeSet::new(),
            keep_failed: BTreeSet::new(),
            kept_last: BTreeMap::new(),
            page_looks: 0,
            as_synced: BTreeMap::new(),
            synced_ended: BTreeSet::new(),
            kept_beside_bad: BTreeSet::new(),
            opened: BTreeMap::new(),
            damage_seen: None,
            ever_saved: BTreeSet::new(),
            new_bases: 0,
            last_sync_saved: None,
            last_page_sync: String::new(),
            failed_back: BTreeSet::new(),
            holon_deleted: BTreeSet::new(),
            failed_new: BTreeSet::new(),
            failed_twice: BTreeSet::new(),
            unsaved: Unsaved::default(),
            failed_new_ids: BTreeSet::new(),
            marked_new: Vec::new(),
            failed_lines: BTreeSet::new(),
            mark_saved: false,
            recorded: false,
            write_not_read: Default::default(),
            landed: None,
            save_under_write: None,
            recorded_words: BTreeSet::new(),
            open_at_start: BTreeSet::new(),
            base_in_doubt: false,
            start_base: None,
            ended_after_base: false,
            listed: false,
            back_unlisted: false,
            half_saved: false,
            new_empty_page: false,
            saves_without_folder: 0,
            violations: Vec::new(),
            trace: Vec::new(),
            parked: Vec::new(),
            after_done: false,
            decided_none: false,
            second: None,
        }
    }

    /// From the first start on a second known file stands in the vault.
    pub fn add_second(&mut self) {
        let second = Second::new(self.store.mem.version_text());
        self.disk.second = Some(second.on_disk());
        self.second = Some(second);
    }

    pub fn start(&mut self) {
        assert!(self.core.is_none(), "a start while the core runs");
        self.starts += 1;
        self.store.restart(self.starts);
        self.ever_saved = self.saved_words();
        let record = self.records.disk.files.iter().find(|r| r.file == self.file);
        self.open_at_start = match record.and_then(|r| Some(&r.open_write.as_ref()?.change)) {
            Some(FileChange::New { text, .. } | FileChange::Exchange { text, .. }) => {
                words_in(text)
            }
            _ => BTreeSet::new(),
        };
        self.counts.add("start");
        let left = Left {
            deleted: self.page_is_deleted(),
            file: self.disk.text(self.file.as_str()).is_some(),
            saved: &self.records.disk,
        };
        self.came.started(!left.deleted);
        self.removal.started(&left, &self.file);
        self.start_read = left.deleted.then(BTreeSet::new);
        // Without the folder the load is an error, and the shell tries again.
        (self.disk.folder_gone, self.back_unlisted) = (false, false);
        let mut loaded = self
            .records
            .load(&self.disk.slot_texts())
            .expect("the world record store loads");
        self.loaded_records |= !(loaded.files.is_empty() && loaded.no_file.is_empty());
        (loaded.files).extend(self.second.as_ref().map(|s| s.record.clone()));
        self.kept_last = (loaded.kept.iter())
            .map(|row| (row.at.as_str().to_string(), row.saved))
            .collect();
        let (core, effects) = FileSync::start(loaded, super::property::format(), self.now);
        self.core = Some(core);
        self.spawn(effects);
        self.step(Event::Watching(true));
        self.step(Outside::FeedRestarted.event(&self.store));
    }

    /// The end of the process at this step. Disk, saved store and saved records
    /// stay.
    pub fn crash(&mut self) {
        self.counts.add("crash");
        self.ended_after_base = true;
        self.running.clear();
        assert!(self.hub.is_empty(), "a port call outlived its future");
        self.stages.clear();
        self.disk.removals_stop();
        self.disk.hung_looks.clear();
        self.base_in_doubt = self.bases.len() > 1;
        let record = self.records.disk.files.iter().find(|r| r.file == self.file);
        self.start_base = record.and_then(|r| match &r.base {
            Base::Known { text, .. } => Some(text.to_string()),
            _ => None,
        });
        self.in_doubt = self.in_doubt.take().or(self.marked.clone());
        self.second_in_doubt = None;
        self.parked.clear();
        self.hung.clear();
        self.came.crash();
        self.hung_write = None;
        // The core does not load the mark of a file without a record.
        self.mark_forgotten = self.records.marked_without_record.contains(&self.file);
        if self.mark_forgotten {
            let cut: Vec<_> = self.take_ins.iter().map(|t| Some(t.effect)).collect();
            let before = self.pasted_deleted.len() + self.deleted_again.len();
            self.pasted_deleted.retain(|(_, d)| !cut.contains(d));
            self.deleted_again.retain(|(_, d)| !cut.contains(d));
            if self.pasted_deleted.len() + self.deleted_again.len() < before {
                self.counts
                    .add("a crash forgets a mark of a file without a record");
            }
        }
        self.take_ins.clear();
        self.slot_work.clear();
        self.answer_work.clear();
        self.answers_waiting.clear();
        self.write_not_read = Default::default();
        self.apply_landed = None;
        self.after_apply.crash();
        (self.first_taken, self.listed) = (false, false);
        (self.stale_run, self.read_since_start) = (0, false);
        if let Some(landed) = &mut self.landed {
            landed.known = false;
        }
        self.core = None;
        self.inbox.clear();
        self.came.clock_starts_again();
        self.now.awake = Duration::ZERO;
        self.file_went_at = Duration::ZERO;
    }

    fn spawn(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            let id = effect.id;
            if let (Work::Job(job), Some(second)) = (&effect.work, &self.second)
                && second.has_job(job)
            {
                let running = Box::pin(carry_out(effect, self.ports));
                self.running.push((id, false, running));
                continue;
            }
            if let Work::Job(job) = &effect.work {
                self.counts.add(format!("job {}", job_name(job)));
                self.trace.push(format!("  -> job {}", job_name(job)));
                self.came.job_began(id, job, self.now.awake);
                self.write_not_read.job(job);
                if !matches!(job, Job::TakeSlot(_)) && !self.needed_by_gone_file(job) {
                    self.jobs += 1;
                }
            }
            if let Work::Job(Job::Answer(asked, answer)) = &effect.work {
                self.answer_work.insert(id, (asked.clone(), answer.clone()));
                self.answer_jobs.push(id);
                self.answer_in_doubt = false;
            }
            if let Work::Job(Job::TakeSlot(slot)) = &effect.work
                && self.disk.inode_of(&slot.0).is_some()
            {
                self.slot_work.insert(id, BTreeSet::new());
            }
            let take_in = matches!(&effect.work, Work::Job(Job::TakeIn(_)));
            if take_in {
                self.mark_forgotten = false;
                self.take_ins.push(TakeInSeen {
                    effect: id,
                    calls: BTreeSet::new(),
                    read: None,
                    clean: true,
                    start: self.now.awake,
                    applied: false,
                    landed: false,
                    met_damage: false,
                    folder_gone: self.disk.folder_gone,
                });
            }
            self.running
                .push((id, take_in, Box::pin(carry_out(effect, self.ports))));
        }
        self.poll_all();
    }

    fn poll_all(&mut self) {
        loop {
            let mut cx = Context::from_waker(Waker::noop());
            let mut ended = Vec::new();
            let (hub, take_ins) = (&self.hub, &mut self.take_ins);
            let (answers, answer_calls) = (&self.answer_jobs, &mut self.answer_calls);
            let slot_work = &mut self.slot_work;
            self.running.retain_mut(|(id, take_in, future)| {
                let open = hub.open_ids();
                let end = future.as_mut().poll(&mut cx);
                if *take_in {
                    let seen = take_ins.iter_mut().find(|t| t.effect == *id).unwrap();
                    seen.calls
                        .extend(hub.open_ids().into_iter().filter(|c| !open.contains(c)));
                }
                if let Some(calls) = slot_work.get_mut(id) {
                    let new = hub.open_ids().into_iter().filter(|c| !open.contains(c));
                    calls.extend(new);
                }
                if answers.contains(id) {
                    let new = hub.open_ids().into_iter().filter(|c| !open.contains(c));
                    answer_calls.extend(new.map(|c| (c, *id)));
                }
                match end {
                    Poll::Ready(end) => {
                        ended.push((*id, end));
                        false
                    }
                    Poll::Pending => true,
                }
            });
            let answered = self.answer_second();
            for id in self.hub.open_ids() {
                self.came.asked(id, self.hub.holds(id), self.now.awake);
            }
            if ended.is_empty() && !answered {
                self.note_opened();
                return;
            }
            for (id, end) in ended {
                self.answers_ended += u64::from(self.answer_jobs.contains(&id));
                if let Some(done) = self.answer_work.remove(&id) {
                    self.answers_waiting.retain(|waits| *waits != done);
                }
                self.take_in_ended(id);
                self.came.job_ended(id);
                self.slot_work.remove(&id);
                self.step(Event::Ended(id, end));
            }
        }
    }

    /// Ends the open calls about the second file. True when there was one.
    fn answer_second(&mut self) -> bool {
        let Some(second) = &self.second else {
            return false;
        };
        let mut answered = false;
        for id in self.hub.open_ids() {
            if !self.hub.open_matches(id, |call| second.is_asked(call)) {
                continue;
            }
            let call = self.hub.take(id);
            match second.answer(call, &self.disk, &mut self.store) {
                Ok(reply) => {
                    self.hub.end(id, reply);
                    answered = true;
                }
                Err(rest) => self.hub.put_back(id, rest),
            }
        }
        answered
    }

    fn note_opened(&mut self) {
        for id in self.hub.open_ids() {
            if matches!(self.hub.open_kind(id), Kind::Change | Kind::List)
                && !self.opened.contains_key(&id)
            {
                self.opened
                    .insert(id, (self.now.awake, self.ever_saved.clone()));
            }
        }
    }

    /// The words of the page in the store on the disk.
    fn saved_words(&self) -> BTreeSet<String> {
        let mut on_disk = self.store.clone();
        on_disk.mem = on_disk.saved.clone();
        super::oracle::store_words(&on_disk, &super::case::page_id())
    }

    fn told_text(&mut self) {
        self.known_text = self.file_text();
    }

    /// What the core has of the page for a save: `known`, and while the last
    /// base is in doubt, the base of the record that the start read.
    pub fn known_to_core(&self, known: &str) -> String {
        let start = self.start_base.as_deref().filter(|_| self.base_in_doubt);
        format!("{known}\n{}", start.unwrap_or_default())
    }

    /// The text that both sides had last, as the core knows it, for a save of
    /// `saved`, with the lines of [`hung_lines`]. After an end of the process
    /// that lost the last one: the lines of `saved` in which nobody typed and
    /// that are as in the saved base or as the open write of the saved record
    /// left them, because the core cannot see that they were saved again.
    pub fn base_text(&mut self, saved: &str, typed: &BTreeSet<String>) -> String {
        if !self.base_in_doubt {
            let mut known = self.bases.last().cloned().unwrap_or_default();
            let again = hung_lines(self.hung_write.as_deref(), saved, typed);
            if !again.is_empty() {
                self.counts
                    .add("a line of a write whose end hangs is saved again");
            }
            known.push_str(&again);
            return known;
        }
        let Some(record) = self.records.disk.files.iter().find(|r| r.file == self.file) else {
            return String::new();
        };
        let base = match &record.base {
            Base::Known { text, .. } => line_values(text),
            _ => BTreeSet::new(),
        };
        let written = match record.open_write.as_ref().map(|w| &w.change) {
            Some(FileChange::New { text, .. } | FileChange::Exchange { text, .. }) => {
                line_values(text)
            }
            _ => BTreeSet::new(),
        };
        let mut not_judged = String::new();
        for line in line_values(saved) {
            if typed.contains(&line.0) {
                continue;
            }
            if base.contains(&line) {
                self.counts
                    .add("a line of the saved base is saved again after a lost base");
            } else if written.contains(&line) {
                self.counts
                    .add("a line of the saved open write is saved again after a lost base");
            } else {
                continue;
            }
            not_judged.push_str(&format!("{}\n", line.1));
        }
        // The file showed these lines and Holon read them back.
        let (words, page) = (words_in(saved), words_in(&self.file_text()));
        for line in base.intersection(&written) {
            let of_line = words_in(&line.1);
            if !of_line.is_disjoint(&words) || of_line.is_disjoint(&page) {
                continue;
            }
            self.counts.add(
                "a save lacks a line that both texts of the saved record have, after a lost base",
            );
            not_judged.push_str(&format!("{}\n", line.1));
        }
        not_judged
    }

    /// The page that a write of Holon took off its path, while nothing is
    /// there yet.
    pub fn page_off(&self) -> Option<&str> {
        self.disk.page_off(self.file.as_str())
    }

    /// The text with which the file `inode` came off for the core, while its
    /// saved slot row still compares with it. A program can save between this
    /// row and the exchange, so the disk can have another text by then.
    fn came_off_text(&self, inode: u64) -> Option<String> {
        let old = self.old_text_of_slot(inode)?;
        let mut rows = self.records.disk.slots.iter();
        let taken =
            rows.any(|row| self.disk.inode_of(&row.name.0) == Some(inode) && row.changed.is_some());
        let on_disk = self.disk.inodes[&inode].came_off.as_ref() == Some(&old);
        still_the_first_text(taken, on_disk).then_some(old)
    }

    /// The lines of `text` as the saved row of the slot has them, while the
    /// text that came off had no line with their id: a take-in kept them from
    /// the last sync, so to the core they were never away.
    pub fn lines_never_lost(&self, inode: u64, text: &str) -> Vec<String> {
        let (Some(old), Some(off)) = (
            self.old_text_of_slot(inode),
            &self.disk.inodes[&inode].came_off,
        ) else {
            return Vec::new();
        };
        planted_faults::fault!(
            "holon-file-sync::judge-a-line-that-a-slot-never-lost-is-typed-again",
            never_lost(&old, off, text),
            Vec::new()
        )
    }

    pub fn came_off_with(&self, inode: u64, text: &str) -> bool {
        self.came_off_text(inode).as_deref() == Some(text)
    }

    /// The text with which the core compares the slot of the file `inode`, as
    /// its saved row has it.
    pub fn old_text_of_slot(&self, inode: u64) -> Option<String> {
        let mut rows = self.records.disk.slots.iter();
        let row = rows.find(|row| self.disk.inode_of(&row.name.0) == Some(inode))?;
        match &row.old {
            Base::Known { text, .. } => Some(text.to_string()),
            _ => None,
        }
    }

    /// The words of the lines that the page shows as in the saved base.
    pub fn unchanged_words(&self) -> BTreeSet<String> {
        let base = self
            .records
            .disk
            .files
            .iter()
            .find(|r| r.file == self.file)
            .map(|r| &r.base);
        let (Some(Base::Known { text, .. }), Some(page)) =
            (base, self.disk.text(self.file.as_str()))
        else {
            return BTreeSet::new();
        };
        let lines = line_values(text);
        lines
            .intersection(&line_values(page))
            .flat_map(|line| words_in(&line.1))
            .collect()
    }

    /// The lines of `text` that are as they came off in the file `inode`, while
    /// the slot row that the core saved last still compares with that text.
    pub fn came_off_lines(&self, inode: u64, text: &str) -> BTreeSet<(String, String)> {
        let Some(old) = self.came_off_text(inode) else {
            return BTreeSet::new();
        };
        let mut again: BTreeSet<_> = line_values(&old)
            .intersection(&line_values(text))
            .cloned()
            .collect();
        // A line that lost only its id is the old line, when that one has no
        // other partner.
        let (Ok(old), Ok(new)) = (read_outline(&old), read_outline(text)) else {
            return again;
        };
        let mut free: Vec<_> = old
            .lines
            .iter()
            .filter(|l| l.id.is_some() && !new.lines.iter().any(|n| n.id == l.id))
            .collect();
        for line in new.lines.iter().filter(|l| l.id.is_none()) {
            if let Some(at) = free
                .iter()
                .position(|l| (&l.text, &l.shown) == (&line.text, &line.shown))
            {
                free.remove(at);
                again.insert((
                    line.text.clone(),
                    format!("{} :p={:?}", line.text, line.shown),
                ));
            }
        }
        again
    }

    fn base_saved(&mut self) {
        if !self.base_in_doubt {
            self.bases.drain(..self.bases.len().saturating_sub(1));
        }
    }

    /// The text of the last take-in or of the last write.
    pub fn synced_text(&self) -> Option<&str> {
        self.bases.last().map(String::as_str)
    }

    /// The texts that can be the last sync: after a crash more than one.
    pub fn synced_texts(&self) -> &[String] {
        match self.base_in_doubt {
            true => &self.bases,
            false => &self.bases[self.bases.len().saturating_sub(1)..],
        }
    }

    /// No start can make the row of this slot again, so its text waits for the
    /// user: the row was cut, or it went with the last commits and the file of
    /// the page lacks a word of the text.
    pub fn row_is_lost(&self, slot: &SlotName) -> bool {
        let words = |name: &str| self.disk.text(name).map(words_in).unwrap_or_default();
        self.records.lost_slot_rows.contains(slot)
            || self.records.rows_gone.contains(slot)
                && (!words(&slot.0).is_subset(&words(super::case::FILE))
                    || self.has_another_title(slot)
                    || self.file_is_garbled())
    }

    /// Nobody can compare the text of a slot with such a file.
    fn file_is_garbled(&self) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-slot-without-its-row-is-compared-with-a-garbled-file",
            (self.disk.text(super::case::FILE)).is_some_and(|text| read_outline(text).is_err()),
            false
        )
    }

    /// The core cannot know that no person typed the title in the slot.
    pub fn has_another_title(&self, slot: &SlotName) -> bool {
        let title = |name: &str| read_outline(self.disk.text(name)?).ok()?.title;
        planted_faults::fault!(
            "holon-file-sync::judge-a-title-that-only-a-slot-without-its-row-has-is-no-value",
            title(super::case::FILE)
                .zip(title(&slot.0))
                .is_some_and(|(file, slot)| file != slot),
            false
        )
    }

    fn shows_deletion(&self, reply: &Reply) -> bool {
        self.page_is_deleted()
            && matches!(reply, Reply::View(Ok(view)) if view.pages.iter().any(|p| matches!(p, PageView::Absent)))
    }

    pub fn page_is_deleted(&self) -> bool {
        (self.store.mem.deleted).contains_key(&super::case::page_id())
    }

    /// The file has a text that was not synced, and Holon did not write it.
    pub fn has_unread_save(&self) -> bool {
        let of_holon = |text: &str| {
            (self.synced_texts().iter().map(String::as_str))
                .chain(self.hung_write.as_deref())
                .chain(self.not_told.as_deref())
                .any(|known| known == text)
        };
        self.disk
            .text(self.file.as_str())
            .is_some_and(|text| !of_holon(text))
    }

    /// The last commits are gone, and no record that is left has the text of
    /// the file as its last sync: for the core a program saved it since.
    pub fn is_ahead_of_older_records(&self) -> bool {
        let text = self.disk.text(self.file.as_str());
        let known = |r: &FileRecord| {
            r.file == self.file
                && matches!(&r.base, Base::Known { text: of, .. } if Some(&**of) == text)
        };
        planted_faults::fault!(
            "holon-file-sync::judge-older-records-know-the-text-of-the-file",
            self.records.went_back && text.is_some(),
            false
        ) && !self.records.disk.files.iter().any(known)
    }

    /// A slot has a text that Holon did not take in, and the removal of the
    /// file did not run yet. After it such a text goes to a kept copy.
    pub fn has_unread_slot(&self) -> bool {
        let text = |slot: &SlotName| self.disk.text(&slot.0).map(TextHash::of);
        !self.removal_ran && super::page_deleted::unread_in_slot(&self.records.disk, text)
    }

    /// The words of the write that the last start found open, without those
    /// that the store has. A save into a slot has none.
    pub fn own_write(&self, slot: bool) -> BTreeSet<String> {
        if slot {
            return BTreeSet::new();
        }
        let store = super::oracle::store_words(&self.store, &super::case::page_id());
        self.open_at_start.difference(&store).cloned().collect()
    }

    /// A write of the page without this line can still come into the file, or
    /// came into it without a new base: open, hung, or not told to the core.
    pub fn write_without(&self, line: &EntityUri) -> bool {
        let lacks = |text: &str| !has_id(text, line.id());
        let open = |call: &Call| match call {
            Call::Change(
                change @ (FileChange::New { text, .. } | FileChange::Exchange { text, .. }),
                _,
            ) => *change.path() == self.file && lacks(text),
            _ => false,
        };
        self.hub.any_open(open)
            || self.hung_write.as_deref().is_some_and(lacks)
            || self.not_told.as_deref().is_some_and(lacks)
    }

    /// The start lost the last records, and `text` is the base of the record
    /// that it read: the core sees no change in it.
    pub fn start_base_again(&self, text: &str) -> bool {
        let older = self.records.went_back && self.ended_after_base;
        planted_faults::fault!(
            "holon-file-sync::judge-the-text-of-an-older-record-is-an-edit",
            older && self.start_base.as_deref() == Some(text),
            false
        )
    }

    /// The last sync, when the core surely knows it.
    pub fn sure_base(&self) -> Option<&str> {
        self.bases
            .last()
            .filter(|_| !self.base_in_doubt && !self.ended_after_base)
            .map(String::as_str)
    }

    fn new_base(&mut self, text: String) {
        self.new_bases += 1;
        self.open_at_start.clear();
        self.hung_write = None;
        self.base_in_doubt = false;
        self.ended_after_base = false;
        // A write puts the ids into the text that a take-in read.
        let known = super::page_deleted::is_last_sync_but_ids(&self.last_page_sync, &text);
        if !text.is_empty() && !known {
            self.last_page_sync = text.clone();
        }
        self.bases.push(text);
    }

    fn doubt(&mut self, text: Option<String>, by: Option<EffectId>) {
        let Some(text) = text else { return };
        self.in_doubt = Some(match self.in_doubt.take() {
            Some(Doubt::NotKnown) => Doubt::NotKnown,
            Some(old) if old.of_another(Some(&text)) => {
                self.second_in_doubt = by;
                Doubt::NotKnown
            }
            _ => Doubt::Known(text),
        });
        self.marked = self.in_doubt.clone();
    }

    /// While the page is damaged, its saved record keeps its last text and its
    /// ids. Only a take-in that landed before the core saw
    /// the damage saves the text that it read.
    fn record_stands(&mut self, changes: &[RecordChange]) {
        self.counts.add("records saved while the page is damaged");
        let saved = self.records.disk.files.iter().find(|r| r.file == self.file);
        let text = |r: &FileRecord| match &r.base {
            Base::Known { text, .. } => Some(text.clone()),
            Base::None | Base::NotKnown(_) => None,
        };
        let landed = self.apply_landed.as_deref();
        let of_take_in = |change: &RecordChange| matches!(change, RecordChange::Record(new) if new.file == self.file && landed.is_some() && text(new).as_deref() == landed);
        let stands = |change: &RecordChange| match change {
            RecordChange::Record(new) if new.file == self.file => match saved {
                Some(old) => (text(old), &old.new_ids) == (text(new), &new.new_ids),
                None => text(new).is_none() && new.new_ids.is_empty(),
            },
            RecordChange::End { file, .. } => *file != self.file,
            _ => true,
        };
        if changes
            .iter()
            .any(|change| !stands(change) && of_take_in(change))
        {
            self.counts
                .add("a take-in that landed saves its text while the page is damaged");
        }
        let other_base = |change: &&RecordChange| {
            matches!(change, RecordChange::Record(new) if new.file == self.file
                && new.being_taken_in.is_none() && landed.is_some() && text(new).as_deref() != landed)
        };
        if let Some(change) = changes.iter().find(other_base) {
            self.violations.push(format!("the page is damaged, a take-in landed with {landed:?}, and its save has another base: {change:?}"));
        }
        if let Some(change) = changes
            .iter()
            .find(|change| !stands(change) && !of_take_in(change))
        {
            self.violations.push(format!("the page is damaged, and its record {saved:?} changes: {change:?}; the last Apply that landed took in {landed:?}"));
        }
    }

    /// A take-in saves its mark before it changes the store, and a saved record
    /// without the mark ends the doubt.
    fn marks_saved(&mut self, call: u64, changes: &[RecordChange]) {
        for change in changes {
            match change {
                RecordChange::Mark { .. } => {
                    let read = self.take_ins.iter().find(|t| t.calls.contains(&call));
                    let (text, by) = (read.and_then(|t| t.read.clone()), read.map(|t| t.effect));
                    self.doubt(text, by);
                    self.mark_saved = true;
                }
                RecordChange::Record(r) if r.file == self.file && r.being_taken_in.is_none() => {
                    self.recorded |= r.page == super::case::page_id();
                    self.mark_saved = false;
                    self.unsaved.record_saved();
                    self.marked = None;
                    let read = self.taken_in.clone();
                    let by = self.take_ins.iter().find(|t| t.calls.contains(&call));
                    self.doubt_ends(read.as_ref(), by.map(|t| t.effect));
                }
                _ => {}
            }
        }
    }

    /// Holon brought this line back.
    pub fn brought_back(&mut self, line: &EntityUri) {
        if let Some(Doubt::Known(text)) = &self.in_doubt
            && !has_id(text, line.id())
        {
            let during = self.take_ins.last().map(|t| t.effect);
            self.deleted_again.push((line.clone(), during));
        }
    }

    /// A line that is live again needs a new deletion of the user.
    pub fn told_lines_back(&mut self) {
        let live = |line: &EntityUri| self.store.mem.is_live(line);
        self.since_rest.told_then_deleted.retain(|line| !live(line));
    }

    /// Holon deleted this line with this text.
    pub fn deleted(&mut self, line: &EntityUri, content: &str) {
        if let Some(core) = &self.core
            && noted_as_back(line, &self.holon_deleted, &core.notices())
        {
            self.since_rest
                .noted_then_deleted_again
                .insert(line.clone());
        }
        if let Some(core) = &self.core
            && core
                .notices()
                .iter()
                .any(|n| tells_the_line_stands(n, line))
        {
            self.since_rest.told_then_deleted.insert(line.clone());
        }
        self.holon_deleted.insert(line.clone());
        if self.mark_saved && self.failed_lines.contains(line) {
            self.counts
                .add("Holon deletes a line after the Apply of its text failed");
            self.failed_back.insert(line.clone());
        }
        if let Some(core) = &self.core
            && noted_as_new(
                line,
                content,
                (&self.failed_new, &self.failed_new_ids),
                &core.notices(),
            )
        {
            self.since_rest.noted_then_deleted.insert(line.clone());
        }
        let of_base = self.bases.last().is_some_and(|t| has_id(t, line.id()));
        let in_doubt = matches!(&self.in_doubt, Some(Doubt::Known(text)) if read_outline(text)
            .is_ok_and(|o| o.lines.iter().any(|l| l.id.is_none() && l.text == content)));
        if self.mark_forgotten && !of_base && in_doubt {
            self.counts
                .add("Holon deletes a line after a stop forgot the mark of its file");
        }
        if deletion_needs_notice(self.mark_forgotten, of_base, in_doubt) {
            let during = self.take_ins.last().map(|t| t.effect);
            self.pasted_deleted.push((line.clone(), during));
        }
    }

    fn take_in_ended(&mut self, id: EffectId) {
        let Some(at) = self.take_ins.iter().position(|t| t.effect == id) else {
            return;
        };
        let seen = self.take_ins.remove(at);
        let page = super::case::page_id();
        // It could not save its record, and it changed nothing.
        if seen.folder_gone && !seen.applied {
            self.counts
                .add("a take-in without an Apply while the folder is gone is no base");
            return;
        }
        if !seen.landed && self.now.awake > seen.start + JOB_LIMIT {
            self.counts
                .add("a take-in that passed its limit before its Apply landed is no base");
            return;
        }
        let Some(read) = seen.read.filter(|text| {
            seen.clean
                && !seen.met_damage
                && read_outline(text).is_ok_and(|o| !o.lines.is_empty())
                && !self.page_refused(&page)
        }) else {
            return;
        };
        self.first_taken = true;
        self.new_base(read.clone());
        self.deleted_again.retain(|(_, during)| *during != Some(id));
        self.pasted_deleted
            .retain(|(_, during)| *during != Some(id));
        self.doubt_ends(Some(&read), Some(id));
    }

    /// The take-in `by` has a known end, so its own text is in no doubt.
    fn doubt_ends(&mut self, read: Option<&String>, by: Option<EffectId>) {
        if let Some(doubt) = self.in_doubt.take() {
            let own = by.is_some() && self.second_in_doubt == by;
            let own = planted_faults::fault!(
                "holon-file-sync::judge-a-take-in-with-a-known-end-is-in-doubt",
                own,
                false
            );
            self.two_in_doubt = doubt == Doubt::NotKnown && !own;
            self.doubt_used |= doubt.of_another(read);
        }
    }

    pub fn step(&mut self, event: Event) {
        let record = (self.records.disk.files.iter()).find(|r| r.file == self.file);
        self.free_by_holon |= record.is_none() && self.page_is_deleted();
        self.file_deleted &= self.disk.text(self.file.as_str()).is_none();
        self.free_by_holon &= self.disk.text(self.file.as_str()).is_none()
            && record.is_none_or(|r| r.open_write.is_some());
        let Some(core) = self.core.as_mut() else {
            return;
        };
        if !matches!(event, Event::Ended(..)) {
            let mut line = format!("{:?} {event:?}", self.now.awake);
            line.truncate(line.floor_char_boundary(160));
            self.trace.push(line);
        }
        if let Event::Answer(asked, answer) = &event {
            if self.came.answered(&self.traced, asked, answer) {
                self.counts
                    .add("an answer ends a question that came since the rest");
            }
            let given = (asked.clone(), answer.clone());
            if !self.answers_waiting.contains(&given) {
                self.answers_waiting.push(given);
            }
        }
        let effects = core.step(event, self.now);
        let notices = core.notices();
        if notices != self.traced {
            self.trace.push(format!("  notices {notices:?}"));
            self.traced = notices.clone();
        }
        self.look_at_notices(notices);
        self.file_texts.saw(self.disk.text(self.file.as_str()));
        self.spawn(effects);
    }

    /// A program saves by a delete and a create, and the file is away between
    /// the two: the world holds back the end of each call that would tell that
    /// it is gone. Each rest begins with the second half, so the hold has an
    /// end.
    fn away_in_a_save(&self) -> bool {
        self.half_saved
            && !self.free_by_holon
            && !self.page_is_deleted()
            && !self.disk.folder_gone
            && self.disk.text(self.file.as_str()).is_none()
            && self.stages.is_empty()
            && !self
                .hub
                .any_open(|c| matches!(c, Call::Change(change, _) if *change.path() == self.file))
    }

    /// A program emptied the file and writes it again, before its first
    /// take-in: an empty file without a record gets a page of its own, and then
    /// the file names another page than its record.
    pub fn emptied_without_record(&self) -> bool {
        self.disk.text(self.file.as_str()) == Some("") && self.has_no_record()
    }

    pub fn has_no_record(&self) -> bool {
        !self.records.disk.files.iter().any(|r| r.file == self.file)
    }

    /// A file that a person deleted needs one job that ends its record, and one
    /// that decides about its page.
    fn needed_by_gone_file(&mut self, job: &Job) -> bool {
        let Job::PageLost(page) = job else {
            return false;
        };
        let recorded = self.records.disk.files.iter().any(|r| r.page == *page);
        let cause = if recorded {
            "a job ends the record of a deleted file"
        } else {
            "a job decides about the page of a deleted file"
        };
        let needed = self.file_deleted && self.gone_file_jobs.insert(cause);
        if needed {
            self.counts.add(cause);
        }
        needed
    }

    /// The page is live again, and a person deleted its file beside it.
    pub fn waits_for_join(&self) -> bool {
        let writes =
            (self.records.disk.files.iter()).any(|r| r.file == self.file && r.open_write.is_some());
        self.file_deleted
            && self.store.mem.is_live(&super::case::page_id())
            && !self.page_is_deleted()
            && !self.free_by_holon
            && !self.disk.folder_gone
            && self.disk.text(self.file.as_str()).is_none()
            && self.stages.is_empty()
            && !writes
            && !self
                .hub
                .any_open(|c| matches!(c, Call::Change(change, _) if *change.path() == self.file))
    }

    fn held_back(&self) -> bool {
        self.away_in_a_save() || (self.emptied_without_record() && !self.new_empty_page)
    }

    /// The saves that wait: the saves of one store land in the order of their
    /// starts. Such a call can only end with an error.
    pub fn waiting_saves(&self) -> Vec<u64> {
        let open = self.hub.open_ids();
        [Kind::Save, Kind::SaveRecords]
            .into_iter()
            .flat_map(|kind| {
                let mut saves: Vec<u64> = open
                    .iter()
                    .copied()
                    .filter(|&id| self.hub.open_kind(id) == kind)
                    .collect();
                saves.sort();
                saves.into_iter().skip(1)
            })
            .collect()
    }

    /// The open calls that can end now.
    pub fn free_ids(&mut self) -> Vec<u64> {
        let waiting = self.waiting_saves();
        let mut open = self.hub.open_ids();
        open.retain(|id| !self.parked.contains(id) && !waiting.contains(id));
        if !self.held_back() {
            return open;
        }
        let file = self.file.clone();
        let free: Vec<u64> = open
            .iter()
            .copied()
            .filter(|&id| {
                !self.hub.open_matches(id, |c| match c {
                    Call::Read(f) => *f == file,
                    Call::List(..) => true,
                    _ => false,
                })
            })
            .collect();
        if free.len() < open.len() {
            self.counts.add(if self.away_in_a_save() {
                "gone_held_back"
            } else {
                "emptied before the first take-in, held back"
            });
        }
        free
    }

    pub fn open_kind_of(&self, id: u64) -> Kind {
        self.hub.open_kind(id)
    }

    /// The line is new by a text whose Apply had no known end.
    pub fn new_in_failed(&self, id: &EntityUri, text: &str) -> bool {
        self.failed_new.contains(text) || new_of_twice(&self.failed_twice, id, text)
    }

    /// The line is new by a text whose mark was saved at a crash. Whether the
    /// core cannot know if Holon deleted it.
    pub fn new_in_marked(&self, id: &EntityUri, text: &str) -> Option<bool> {
        let marked = self.marked_new.iter();
        marked.filter_map(|m| m.unsure(id, text)).max()
    }

    /// [`super::page_deleted::unread`] for the text of the page file.
    pub fn unread_text(&self) -> Option<&'static str> {
        let file = self.file.as_str();
        let garbled = (self.disk.text(file)).is_some_and(|text| read_outline(text).is_err());
        super::page_deleted::unread(self.disk.is_cut(file), garbled, self.page_is_deleted())
    }

    /// A program saved into the page.
    pub fn page_saved(&mut self) {
        self.saved_since_removal = true;
        let record = (self.records.disk.files.iter()).any(|r| r.file == self.file);
        let text = self.disk.text(self.file.as_str()).map(str::to_string);
        self.last_sync_saved = text.filter(|text| {
            let same = super::page_deleted::is_last_sync_but_ids;
            self.page_is_deleted() && record && same(&self.last_page_sync, text)
        });
        let unread = self.unread_text();
        self.removal
            .page_saved(&self.records.disk, &self.file, unread);
        let ids = |text: &str| -> BTreeSet<EntityUri> {
            let lines = read_outline(text).map(|o| o.lines).unwrap_or_default();
            lines
                .iter()
                .filter_map(|l| l.id.as_deref())
                .map(EntityUri::block)
                .collect()
        };
        let open = self.hub.pick_open(|call| match call {
            Call::Change(FileChange::Exchange { path, text, .. }, _) if *path == self.file => {
                Some(ids(text))
            }
            _ => None,
        });
        let inode = self.disk.inode_of(self.file.as_str());
        self.save_under_write = open.zip(inode).map(|((write, lines), inode)| {
            let saved = ids(&self.disk.inodes[&inode].text);
            SaveUnderWrite {
                write,
                inode,
                lacks: lines.difference(&saved).cloned().collect(),
                came_off: false,
            }
        });
    }

    /// Ends one open port call, or does the next step of a write.
    pub fn release(&mut self, id: u64, fault: Fault) {
        if self.disk.folder_gone {
            for seen in &mut self.take_ins {
                seen.folder_gone = true;
            }
        }
        if !matches!(fault, Fault::None | Fault::Never)
            && matches!(self.hub.open_kind(id), Kind::Apply | Kind::ApplyDecided)
            && let Some(seen) = self.take_ins.iter().find(|t| t.calls.contains(&id))
            && let Some(text) = seen.read.as_deref().and_then(|t| read_outline(t).ok())
        {
            let ids = text
                .lines
                .iter()
                .filter_map(|l| l.id.as_deref())
                .map(EntityUri::block);
            let new = text.lines.iter().filter(|l| l.id.is_none());
            self.failed_new.extend(new.map(|l| l.text.to_string()));
            self.failed_twice.extend(written_twice(&text.lines));
            self.failed_lines.extend(ids.clone());
            let deleted = &self.store.mem.deleted;
            self.failed_back
                .extend(ids.filter(|id| deleted.contains_key(id) && !self.store.mem.is_live(id)));
        }
        if (fault != Fault::None || self.disk.folder_gone)
            && self.mark_saved
            && let Some(seen) = self.take_ins.iter().find(|t| t.calls.contains(&id))
            && seen.landed
            && let Some(text) = &seen.read
        {
            let store = Rows::of_store(&self.store, &super::case::page_id());
            self.unsaved.failed(text, store.ids().cloned().collect());
        }
        if fault != Fault::None
            && let Some(seen) = self.take_ins.iter_mut().find(|t| t.calls.contains(&id))
        {
            seen.clean = false;
            // The job can pass its limit.
            if matches!(fault, Fault::Hang | Fault::Late) {
                let (text, by) = (seen.read.clone(), seen.effect);
                self.doubt(text, Some(by));
            }
        }
        // Its end does not count as an answer that did something.
        if answer_call_did_nothing(fault, self.disk.folder_gone)
            && let Some(job) = self.answer_calls.get(&id)
        {
            self.answer_jobs.retain(|j| j != job);
        }
        if fault == Fault::Late {
            self.counts
                .add(format!("{:?} Late", self.hub.open_kind(id)));
            self.parked.push(id);
            return;
        }
        let last_open = self.hub.open_ids().into_iter().max();
        let call = self.hub.take(id);
        if matches!((&call, fault), (Call::FreeSlot(f), Fault::Never) if !self.disk.names.contains_key(f.as_str()))
        {
            self.counts
                .add("the disk refuses a free slot for a page without a file");
        }
        let writes = match &call {
            Call::Apply(_) => true,
            Call::Change(change, _) => *change.path() == self.file,
            _ => false,
        };
        if writes && self.damage_seen.is_some_and(|last| id > last) {
            self.violations.push(format!(
                "{:?} of a page that the core saw as damaged",
                call.kind()
            ));
        }
        if matches!(call.kind(), Kind::Read | Kind::Keep | Kind::SaveRecords)
            && matches!(fault, Fault::Before | Fault::After | Fault::Never)
            && let Some(job) = self.answer_calls.get(&id)
        {
            self.answer_jobs.retain(|j| j != job);
            self.answer_work.remove(job);
            let saves = call.kind() == Kind::SaveRecords;
            self.answer_in_doubt = saves && fault != Fault::Before;
            self.counts.add(match call.kind() {
                Kind::SaveRecords => "a save of the records of an answer failed",
                Kind::Keep => "a kept copy of an answer failed",
                _ => "a read of an answer failed",
            });
        }
        if let Call::ReadSlot(slot) = &call
            && fault == Fault::None
            && let Some(text) = self.disk.text(&slot.0).map(str::to_string)
        {
            self.slot_reads.extend(words_in(&text));
            self.core_read(&text);
        }
        let looks = match &call {
            Call::Read(file) => *file == self.file && matches!(fault, Fault::None | Fault::Hang),
            Call::Change(change, _) => {
                *change.path() == self.file && !matches!(fault, Fault::Before | Fault::Never)
            }
            _ => false,
        };
        self.page_looks += u64::from(looks);
        if let Call::LookAtSlot(slot) = &call {
            match fault {
                Fault::Hang => self.disk.hung_looks.insert(slot.0.clone()),
                _ => self.disk.hung_looks.remove(&slot.0),
            };
        }
        if let Call::LookAtSlot(slot) | Call::ReadSlot(slot) = &call {
            *self.slot_looks.entry(slot.0.clone()).or_default() += 1;
        }
        let of = match &call {
            Call::View(wants) => format!(" of {:?}", wants.pages),
            Call::Read(file) if self.disk.folder_gone => {
                format!(" of {}, no folder,", file.as_str())
            }
            Call::Read(file) => format!(" of {}", file.as_str()),
            Call::LookAtSlot(slot) | Call::ReadSlot(slot) => format!(" of {}", slot.0),
            _ => String::new(),
        };
        self.trace.push(format!(
            "{:?} {:?}{of} ends {fault:?}",
            self.now.awake,
            call.kind()
        ));
        self.counts.add(format!("{:?} {:?}", call.kind(), fault));
        if call.kind() == Kind::View && std::mem::take(&mut self.after_done) && fault != Fault::None
        {
            self.counts.add(format!("View {fault:?} after Done"));
        }
        let work = if fault == Fault::Hang {
            Fault::None
        } else {
            fault
        };
        if let Call::Change(change, slot) = &call {
            if !self.stages.contains_key(&id)
                && self.read_first
                && !self.read_since_start
                && matches!(change, FileChange::Exchange { .. })
            {
                self.violations.push(format!(
                    "the file was written before it was read since the start: {change:?}"
                ));
            }
            if let FileChange::New { text, .. } | FileChange::Exchange { text, .. } = change {
                self.linked |= *change.path() == self.file && names_page(text);
                let lacks = lacks_saved(
                    &super::oracle::words_in(text),
                    &super::oracle::store_words(&self.store, &super::case::page_id()),
                    &self.saved_words(),
                );
                let before = &self.opened[&id].1;
                if lacks.iter().any(|w| before.contains(w)) {
                    self.counts
                        .add("a write has a word that only a save before it had");
                }
                if let Some(word) = lacks.difference(before).next() {
                    self.violations.push(format!(
                        "{word} goes into the file, and the store on the disk lacks it"
                    ));
                }
            }
            let step = self
                .disk
                .change_step(change, slot, work, self.stages.remove(&id));
            if let Some(save) = &mut self.save_under_write {
                save.came_off |=
                    save.write == id && self.disk.inode_of(&slot.0) == Some(save.inode);
            }
            match step {
                Err(stage) => {
                    self.counts.add(match stage {
                        Stage::Off { .. } => "no-swap page off",
                        Stage::Part { .. } => "no-swap first part",
                        Stage::Spare => "no-swap spare file",
                        Stage::Twice => "no-swap file twice",
                    });
                    self.stages.insert(id, stage);
                    self.hub.put_back(id, call);
                    return;
                }
                Ok(end) => {
                    if *change.path() == self.file {
                        let removes = matches!(change, FileChange::Remove { .. });
                        let nothing = matches!(end, FileEnd::NotStarted(_));
                        if removes && nothing && self.saved_since_removal {
                            self.counts.add(super::page_deleted::SAVE_STAYS);
                        }
                        self.saved_since_removal = super::page_deleted::save_stays(
                            self.saved_since_removal,
                            removes,
                            nothing,
                        );
                        self.write_not_read.ended(change, &end);
                        self.free_by_holon = matches!(change, FileChange::Remove { .. })
                            && self.disk.text(self.file.as_str()).is_none();
                        self.saved_since_removal &= !self.free_by_holon;
                        if self.free_by_holon {
                            self.removal_ran = true;
                            // Else a person had taken the file off.
                            if planted_faults::fault!(
                                "holon-file-sync::judge-a-removal-without-a-file-took-it-off",
                                !matches!(end, FileEnd::Changed { came_off: None, .. }) && !nothing,
                                true
                            ) {
                                self.removal.ran(slot.clone());
                            }
                            self.counts.add(super::page_deleted::REMOVAL_RAN);
                        }
                    }
                    if reads_back_another_text(change, &end) {
                        self.counts.add(READ_BACK_DIFFERS);
                    }
                    if end != FileEnd::NotNew {
                        self.inbox.push(Outside::Touched(change.path().clone()));
                    }
                    if self.disk.text(&slot.0).is_some() {
                        self.landed = Some(Landed {
                            page: self.file_text(),
                            slot: slot.0.to_string(),
                            known: !matches!(end, FileEnd::Changed { now: None, .. }),
                        });
                    }
                    if fault == Fault::Hang {
                        if let FileEnd::Changed { now: Some(_), .. } = end
                            && let FileChange::New { text, .. } | FileChange::Exchange { text, .. } =
                                change
                        {
                            self.hung_write = Some(text.to_string());
                            let store = Rows::of_store(&self.store, &super::case::page_id());
                            let ended = lines_written_without(&mut self.as_synced, text, &store);
                            self.synced_ended.extend(ended);
                        }
                    } else if matches!(end, FileEnd::Changed { now: Some(_), .. }) {
                        self.told_text();
                        let store = Rows::of_store(&self.store, &super::case::page_id());
                        let ended =
                            lines_written_without(&mut self.as_synced, &self.known_text, &store);
                        self.synced_ended.extend(ended);
                        self.new_base(self.known_text.clone());
                        self.not_told = None;
                    } else if let FileChange::New { text, .. } | FileChange::Exchange { text, .. } =
                        change
                    {
                        self.not_told = Some(text.to_string());
                    }
                    self.finish(id, fault, Reply::Change(end));
                    return;
                }
            }
        }
        if let Call::RemoveSlot(slot, decided, without_answer) = &call
            && fault == Fault::None
            && self.disk.slot_goes(slot, decided, *without_answer)
        {
            self.hub.put_back(id, call);
            return;
        }
        let reply = match call.kind() {
            Kind::Read
            | Kind::List
            | Kind::Change
            | Kind::FreeSlot
            | Kind::LookAtSlot
            | Kind::ReadSlot
            | Kind::RemoveSlot
            | Kind::Keep => {
                let reply = self.disk.answer(&call, work);
                if matches!(
                    &reply,
                    Reply::Read(DiskSeen::FolderNotPresent | DiskSeen::Unreadable(_))
                ) && let Some(job) = self.answer_calls.get(&id)
                {
                    self.answer_work.remove(job);
                }
                let in_time = self
                    .now
                    .awake
                    .saturating_sub(self.opened.get(&id).map_or(self.now.awake, |o| o.0))
                    < LIST_LIMIT;
                self.back_unlisted &=
                    !(in_time && fault == Fault::None && matches!(&reply, Reply::List(Ok(_))));
                self.listed |= in_time
                    && fault == Fault::None
                    && matches!(&reply, Reply::List(Ok(l)) if l.unreadable.is_empty());
                match (&call, &reply) {
                    (Call::Keep(copy, _), Reply::Keep(Err(_)))
                        if matches!(fault, Fault::Before | Fault::Never) =>
                    {
                        self.keep_failed.insert(copy.text.to_string());
                    }
                    (Call::Keep(copy, time), Reply::Keep(Ok(at))) => {
                        self.kept_last.insert(at.as_str().to_string(), *time);
                        self.keep_failed.remove(&*copy.text);
                        if self.page_refused(&copy.page) {
                            self.kept_beside_bad.extend(words_in(&copy.text));
                        }
                        if std::mem::take(&mut self.decided_none) {
                            self.counts.add("apply_decided Ok(None) then a copy");
                        }
                        self.inbox.push(Outside::Touched(at.clone()))
                    }
                    (Call::Read(file), Reply::Read(DiskSeen::CutInLetter(seen)))
                        if *file == self.file =>
                    {
                        if fault != Fault::Hang {
                            self.core_read(&seen.text);
                            self.page_read_texts.push(TextHash::of(&seen.text));
                            self.came.page_was_read(&seen.text, true);
                        }
                        self.read_since_start = true;
                    }
                    (Call::Read(file), Reply::Read(DiskSeen::Text(_))) if *file == self.file => {
                        if let Some(seen) = self.take_ins.iter_mut().find(|t| t.calls.contains(&id))
                        {
                            seen.read = self.disk.text(file.as_str()).map(str::to_string);
                            self.taken_in = seen.read.clone();
                        }
                        self.read_since_start = true;
                        let page = self.file_text();
                        self.linked |= names_page(&page);
                        if let Some(landed) = self
                            .landed
                            .as_mut()
                            .filter(|l| fault == Fault::None && l.page == page)
                        {
                            landed.known = true;
                        }
                        if fault != Fault::Hang {
                            self.core_read(&page);
                            self.page_read_texts.push(TextHash::of(&page));
                            let asked = self.hub.open_commits();
                            self.removal.page_read(
                                &self.records,
                                &self.file,
                                &asked,
                                self.now.wall,
                            );
                            self.came.page_was_read(&page, false);
                            self.told_text();
                            if let Some(text) = self.not_told.take_if(|t| *t == self.known_text) {
                                self.new_base(text);
                            }
                        }
                    }
                    _ => {}
                }
                reply
            }
            Kind::View | Kind::Apply | Kind::ApplyDecided | Kind::Save => {
                let mut shown_text = None;
                if matches!(call.kind(), Kind::Apply | Kind::ApplyDecided)
                    && !self.first_taken
                    && let Some(seen) = self.take_ins.iter().find(|t| t.calls.contains(&id))
                    && let Some(read) = seen.read.clone()
                {
                    let lines = page_lines(&self.store, &super::case::page_id());
                    self.early.push((read, lines));
                }
                if matches!(call.kind(), Kind::Apply | Kind::ApplyDecided)
                    && let Some(seen) = self.take_ins.iter_mut().find(|t| t.calls.contains(&id))
                {
                    seen.applied = true;
                    let shown = |t: &&String| {
                        read_outline(t).is_ok_and(|o| o.lines.iter().any(|l| l.shown.is_some()))
                    };
                    shown_text = seen.read.as_ref().filter(shown).cloned();
                }
                if matches!(call.kind(), Kind::View | Kind::ApplyDecided)
                    && self.take_ins.iter().any(|t| t.calls.contains(&id))
                {
                    for marked in &mut self.marked_new {
                        marked.sees(self.store.mem.version_text());
                    }
                }
                let saves = call.kind() == Kind::Save && fault == Fault::None;
                let page = super::case::page_id();
                let before = Rows::of_store(&self.store, &page);
                let hidden = super::oracle::hidden_values(&self.store, &page);
                let no = self.store.change_no;
                let applies = matches!(call.kind(), Kind::Apply | Kind::ApplyDecided);
                let blocks = applies.then(|| self.store.mem.blocks.clone());
                let lived = applies && self.store.mem.is_live(&page);
                let reply = self.store.answer(call, work);
                if lived && !self.store.mem.is_live(&page) {
                    self.removal.went_with_file();
                }
                if let Some(blocks) = blocks {
                    if lived && !self.store.mem.is_live(&page) {
                        let went = blocks.values().filter(|b| !self.store.mem.is_live(&b.id));
                        let values = went.flat_map(|b| unshown_values(b, &page)).collect();
                        self.since_rest.went_unshown.push(values);
                    }
                    self.came.landed(&blocks, &self.store.mem.blocks);
                }
                if let Some(text) = shown_text
                    && work != Fault::Before
                {
                    self.rows_owed = owed_after(self.rows_owed.take(), &reply, (id, text));
                }
                self.deletion_seen |= fault != Fault::Hang && self.shows_deletion(&reply);
                if let Reply::View(Ok(view)) = &reply
                    && view
                        .pages
                        .iter()
                        .any(|page| matches!(page, PageView::Damaged { .. }))
                {
                    self.damage_seen = self.damage_seen.or(last_open);
                    self.counts.add("the core sees a damaged page");
                    if let Some(seen) = self.take_ins.iter_mut().find(|t| t.calls.contains(&id)) {
                        seen.met_damage |= !seen.applied;
                    }
                } else if let Reply::View(Ok(view)) = &reply
                    && !view.pages.is_empty()
                    && self.store.damaged_page().is_none()
                    && self.damage_seen.take().is_some()
                {
                    self.counts
                        .add("the damaged line is gone, the core sees a whole page");
                }
                if self.store.damaged_page().is_some()
                    && matches!(&reply, Reply::ApplyDecided(Ok(Some(_))))
                {
                    self.violations
                        .push("a change of the store is decided on a damaged page".into());
                }
                if saves {
                    let saved = self.saved_words();
                    self.ever_saved.extend(saved);
                }
                if applies
                    && let Some(seen) = self.take_ins.iter().find(|t| t.calls.contains(&id))
                    && let Some(read) = seen.read.clone()
                {
                    if matches!(
                        &reply,
                        Reply::Apply(Ok(Applied::Done(_)))
                            | Reply::ApplyDecided(Ok(Some(Applied::Done(_))))
                    ) {
                        self.after_apply.landed(&read, &before);
                    }
                    if self.store.change_no != no {
                        let after = Rows::of_store(&self.store, &super::case::page_id());
                        for line in after.ids().filter(|id| !before.has(id)) {
                            self.made.insert(line.clone(), self.starts);
                        }
                        self.after_apply.applied(read, fault);
                    }
                }
                if self.store.change_no != no {
                    self.applied(id, &before, hidden);
                }
                if matches!(
                    &reply,
                    Reply::Apply(Ok(Applied::Done(_)))
                        | Reply::ApplyDecided(Ok(Some(Applied::Done(_))))
                ) && let Some(seen) = self.take_ins.iter_mut().find(|t| t.calls.contains(&id))
                {
                    seen.landed = true;
                    for marked in self.marked_new.iter_mut().filter(|m| m.seen.is_some()) {
                        marked.landed = true;
                    }
                    self.apply_landed = seen.read.clone();
                    self.told_lines_back();
                    let store = Rows::of_store(&self.store, &super::case::page_id());
                    for line in store.ids() {
                        self.unsaved.landed(line, store.text_of(line));
                    }
                }
                match &reply {
                    Reply::Apply(Ok(Applied::Stale(_))) => {
                        self.stale_run += 1;
                        self.max_stale_run = self.max_stale_run.max(self.stale_run);
                        self.counts.add("Apply Stale");
                    }
                    Reply::Apply(Ok(applied)) => {
                        self.stale_run = 0;
                        self.after_done = matches!(applied, Applied::Done(_));
                    }
                    Reply::ApplyDecided(Ok(None)) => {
                        self.counts.add("apply_decided Ok(None)");
                        self.decided_none = true;
                        self.counts
                            .add(format!("apply_decided after {} Stale", self.stale_run));
                        self.stale_run = 0;
                    }
                    Reply::ApplyDecided(Ok(Some(applied))) => {
                        self.after_done = matches!(applied, Applied::Done(_));
                        self.counts
                            .add(format!("apply_decided after {} Stale", self.stale_run));
                        self.stale_run = 0;
                    }
                    Reply::ApplyDecided(_) => {
                        self.counts
                            .add(format!("apply_decided after {} Stale", self.stale_run));
                        self.stale_run = 0;
                    }
                    _ => {}
                }
                reply
            }
            Kind::SaveRecords if self.disk.folder_gone => {
                self.saves_without_folder += 1;
                self.counts.add("records not saved: the folder is gone");
                self.records.answer(call, Fault::Before)
            }
            Kind::SaveRecords => {
                if work == Fault::None {
                    self.base_saved();
                }
                if matches!(work, Fault::None | Fault::After)
                    && let Call::SaveRecords(changes) = &call
                {
                    let had = self.records.disk.files.iter().find(|r| r.file == self.file);
                    for change in changes {
                        if let RecordChange::Record(new) = change
                            && new.file == self.file
                        {
                            match self.file_texts.check(&new.base, had.map(|r| &r.base)) {
                                Ok(()) => self.counts.add("a saved base stood in the file"),
                                Err(red) => self.violations.push(red),
                            }
                        }
                    }
                    let ends = |r: &FileRecord| {
                        r.store.is_none()
                            && !self.store.mem.is_live(&r.page)
                            && changes.iter().any(|c| {
                                matches!(c, RecordChange::End { file, page } if (file, page) == (&r.file, &r.page))
                            })
                    };
                    if self.records.disk.files.iter().any(ends) {
                        self.counts.add(
                            "a record without a store version ends for a page that is not in Holon",
                        );
                    }
                    self.marks_saved(id, changes);
                    self.removal
                        .records_saved(changes, &self.file, self.now.wall);
                    if self.damage_seen.is_some_and(|last| id > last) {
                        self.record_stands(changes);
                    }
                    if changes.iter().any(|c| matches!(c, RecordChange::Record(r) if r.file == self.file && r.being_taken_in.is_none())) {
                        self.apply_landed = None;
                    }
                    // After a crash the store must not look
                    // older.
                    for change in changes {
                        if let RecordChange::Record(record) = change
                            && record.file == self.file
                            && record.open_write.is_none()
                            && let Some(landed) = self.landed.as_ref().filter(|l| l.known)
                        {
                            self.recorded_words = words_in(&landed.page);
                        }
                        if let RecordChange::Record(record) = change
                            && let Some(version) = &record.store
                        {
                            self.counts
                                .add("a saved record names a version of the store");
                            if !self.store.saved_has(version) {
                                self.violations.push(format!(
                                    "a saved record names {version:?}, and the saved store has only {:?}",
                                    self.store.saved.version
                                ));
                            }
                        }
                    }
                }
                self.records.answer(call, work)
            }
            Kind::Follow => Reply::Follow(match (work, call) {
                (Fault::None, Call::Follow(text, what)) => {
                    if what == Owed::Rows {
                        let of_now = [self.taken_in.as_ref(), Some(&self.known_text)]
                            .contains(&Some(&text))
                            || text == self.file_text();
                        if self
                            .rows_owed
                            .take_if(|(apply, owed)| id > *apply && (of_now || *owed == text))
                            .is_some()
                        {
                            self.counts.add("rows followed");
                        }
                        self.followed = Some(text);
                    }
                    Ok(())
                }
                _ => Err(holon_file_sync::types::Reason(
                    "the follow-up failed".into(),
                )),
            }),
        };
        self.finish(id, fault, reply);
    }

    /// A line that the core makes again has the hidden value that it had when
    /// the core deleted it.
    fn hidden_comes_back(&mut self, before: &Rows, now: &Rows) {
        let values = super::oracle::hidden_values(&self.store, &super::case::page_id());
        let wall = self.now.wall;
        for (id, away) in &mut self.hidden_away {
            if !now.has(id) || before.has(id) {
                continue;
            }
            away.back = true;
            if wall.0 - away.at.0 > DAY_MS {
                self.counts.add("a line came back after more than a day");
            } else if values.get(id) != Some(&away.value) {
                self.violations.push(format!(
                    "{id} came back with the hidden value {:?}, not {:?}",
                    values.get(id),
                    away.value
                ));
            } else {
                self.counts.add(HIDDEN_BACK);
            }
        }
    }

    fn hidden_goes(&mut self, before: &Rows, hidden: &BTreeMap<EntityUri, Value>) {
        let (store, at) = (&self.store.mem, self.now.wall);
        // Holon deleted the line after it came back.
        self.hidden_away
            .retain(|id, away| !away.back || store.is_live(id));
        for id in before.in_order().iter().filter(|id| !store.is_live(id)) {
            self.hidden_away.remove(id);
            if let Some(value) = hidden.get(id) {
                let (value, back) = (value.clone(), false);
                let away = HiddenAway { value, at, back };
                self.hidden_away.insert(id.clone(), away);
            }
        }
    }

    /// The change of the store of this call landed.
    fn applied(&mut self, call: u64, before: &Rows, hidden: BTreeMap<EntityUri, Value>) {
        let now = Rows::of_store(&self.store, &super::case::page_id());
        self.hidden_comes_back(before, &now);
        self.hidden_goes(before, &hidden);
        if let Some(job) = self.answer_calls.get(&call) {
            let choice = self.answer_work.get(job).map(|(_, answer)| answer.choice);
            self.since_rest
                .hidden_accepted
                .extend(removal_accepted(choice, hidden, &now));
            if choice == Some(Choice::AcceptRemoval) {
                let gone = before.values().into_keys().filter(|id| !now.has(id));
                self.since_rest.removal_accepted.extend(gone);
            }
        }
    }

    fn finish(&mut self, id: u64, fault: Fault, reply: Reply) {
        self.file_texts.saw(self.disk.text(self.file.as_str()));
        self.came.failed(id, &reply);
        if fault == Fault::Hang {
            self.hung.push((id, reply));
        } else {
            let disk = &self.disk;
            let came_off = |slot: &SlotName| disk.inodes[&disk.inode_of(&slot.0)?].came_off.clone();
            self.came.looked(id, &reply, came_off);
            self.hub.end(id, reply);
        }
        self.take_told();
        self.poll_all();
    }

    /// Lets the world go on without faults until a call of this kind is open.
    /// `false`: the core came to rest before, or it waits for a call that
    /// hangs.
    pub fn run_until(&mut self, kind: Kind) -> bool {
        self.run_until_any(&[kind]).is_some()
    }

    /// The same for the first of these kinds.
    pub fn run_until_any(&mut self, kinds: &[Kind]) -> Option<Kind> {
        let from = self.now.awake;
        for _ in 0..STEP_GUARD {
            let free = self.free_ids();
            let mut open = free.iter().map(|&id| self.hub.open_kind(id));
            if let Some(kind) = open.find(|kind| kinds.contains(kind)) {
                return Some(kind);
            }
            if !self.inbox.is_empty() {
                self.deliver(0, false);
            } else if let Some(&id) = free.first() {
                self.release(id, Fault::None);
            } else if self.core.as_ref().is_some_and(FileSync::at_rest)
                || (!self.hung.is_empty()
                    || !self.parked.is_empty()
                    || self.disk.folder_gone
                    || self.disk.part_unreadable
                    || self.disk.page_unreadable
                    || self.disk.not_still
                    || self.store.damaged_page().is_some()
                    || self.held_back())
                    && self.now.awake > from + HANG_LIMIT
            {
                return None;
            } else if self.now.awake > from + LONGEST_REST {
                break;
            } else if !self.go_to_due() {
                // Only the program that took the file away can go on, or the
                // end of a call that hangs, or a change of the damaged page.
                if self.store.damaged_page().is_some()
                    || self.held_back()
                    || !self.hung.is_empty()
                    || !self.parked.is_empty()
                {
                    return None;
                }
                break;
            }
        }
        panic!(
            "no call of kinds {kinds:?} and no rest in {:?}, because of {:?}\n{}",
            self.now.awake - from,
            self.core.as_ref().and_then(FileSync::not_at_rest),
            self.last_steps()
        );
    }

    /// The page is damaged from now on, or whole again.
    pub fn set_damage(&mut self, damage: Option<Damage>) {
        self.damage_seen = None;
        self.store.set_damage(super::case::page_id(), damage);
        self.take_told();
    }

    pub fn take_told(&mut self) {
        for told in self.store.told.drain(..) {
            self.inbox.push(Outside::Store(told));
        }
    }

    fn file_text(&self) -> String {
        self.disk
            .text(self.file.as_str())
            .unwrap_or_default()
            .to_string()
    }

    pub fn deliver(&mut self, at: usize, double: bool) {
        let outside = self.inbox.remove(at);
        if double {
            self.step(outside.event(&self.store));
        }
        self.step(outside.event(&self.store));
    }

    pub fn advance(&mut self, by: Duration) {
        self.now.awake += by;
        self.now.wall = WallTime(self.now.wall.0 + by.as_millis() as i64);
    }

    pub fn sleep(&mut self, by: Duration) {
        self.now.wall = WallTime(self.now.wall.0 + by.as_millis() as i64);
    }

    /// Lets the clock go to the next due time of the core, if there is one.
    pub fn go_to_due(&mut self) -> bool {
        let Some(due) = self.core.as_ref().and_then(FileSync::next_due) else {
            return false;
        };
        if due > self.now.awake {
            self.advance(due - self.now.awake);
        }
        self.step(Event::Due);
        true
    }

    pub fn touched_from_outside(&mut self) {
        self.inbox.push(Outside::Touched(self.file.clone()));
    }

    pub fn count_jobs_from_here(&mut self) {
        self.jobs = 0;
        self.decided_none = false;
    }

    /// A read gave `text` to the core.
    fn core_read(&mut self, text: &str) {
        self.all_reads.extend(words_in(text));
        if self.page_is_deleted()
            && let Some(read) = &mut self.start_read
        {
            read.insert(TextHash::of(text));
        }
    }

    /// A parked call comes back now, without a fault.
    pub fn end_late(&mut self, at: usize) {
        if !self.parked.is_empty() {
            let id = self.parked.remove(at % self.parked.len());
            self.counts.add("late end");
            self.release(id, Fault::None);
        }
    }

    /// The ends of all hung calls come now.
    pub fn end_hung(&mut self) {
        for (id, reply) in std::mem::take(&mut self.hung) {
            self.counts.add("hung call ends at a rest");
            if let Reply::ReadSlot(DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown)) = &reply {
                self.slot_reads.extend(words_in(&shown.text));
            }
            if let Reply::ReadSlot(seen) | Reply::Read(seen) = &reply
                && let DiskSeen::Text(shown) | DiskSeen::CutInLetter(shown) = seen
            {
                self.core_read(&shown.text);
            }
            self.deletion_seen |= self.shows_deletion(&reply);
            self.hub.end(id, reply);
        }
        self.poll_all();
    }

    /// After [`Event::Stop`] the world goes on without faults until the core
    /// is at rest, at most [`STOP_LIMIT`]. `false`: the time was over before.
    pub fn stop(&mut self) -> bool {
        let limit = self.now.awake + STOP_LIMIT;
        self.step(Event::Stop);
        for _ in 0..STEP_GUARD {
            if !self.inbox.is_empty() {
                self.deliver(0, false);
            } else if let Some(&id) = self.free_ids().first() {
                self.release(id, Fault::None);
            } else if self.core.as_ref().is_some_and(FileSync::at_rest) {
                return true;
            } else {
                let due = self.core.as_ref().and_then(FileSync::next_due);
                if due.is_none_or(|due| due > limit) {
                    return false;
                }
                self.go_to_due();
            }
        }
        panic!("no end of a stop after {STEP_GUARD} steps");
    }

    /// The clock goes on for this time, with no fault; each due time comes.
    pub fn pass(&mut self, time: Duration) {
        self.pass_slow(time, &[]);
    }

    /// Each call of these kinds ends so many milliseconds after its start, and
    /// good. Returns how many of them ended.
    pub fn pass_slow(&mut self, time: Duration, slow: &[(Kind, u64)]) -> usize {
        let limit = self.now.awake + time;
        let mut ended = 0;
        for _ in 0..STEP_GUARD {
            let mut free = self.free_ids();
            let mut next_end = None;
            free.retain(|&id| {
                let kind = self.hub.open_kind(id);
                let Some((_, ms)) = slow.iter().find(|(k, _)| *k == kind) else {
                    return true;
                };
                let end = *self.slow_since.entry(id).or_insert(self.now.awake)
                    + Duration::from_millis(*ms);
                if end > self.now.awake {
                    next_end = Some(next_end.map_or(end, |e: Duration| e.min(end)));
                }
                end <= self.now.awake
            });
            let mut too_long = None;
            for id in self
                .wait_limit
                .map(|_| self.waiting_saves())
                .unwrap_or_default()
            {
                let end = *self.waits_since.entry(id).or_insert(self.now.awake)
                    + self.wait_limit.unwrap();
                if end <= self.now.awake {
                    too_long = too_long.or(Some(id));
                } else {
                    next_end = Some(next_end.map_or(end, |e: Duration| e.min(end)));
                }
            }
            if !self.inbox.is_empty() {
                self.deliver(0, false);
            } else if let Some(id) = too_long {
                ended += 1;
                self.counts
                    .add("a save that waits for its turn ends with an error");
                self.release(id, Fault::Before);
            } else if let Some(&id) = free.first() {
                ended += usize::from(self.slow_since.contains_key(&id));
                self.release(id, Fault::None);
            } else if let due = self.core.as_ref().and_then(FileSync::next_due)
                && let Some(end) =
                    next_end.filter(|end| *end <= limit && due.is_none_or(|due| *end < due))
            {
                self.advance(end - self.now.awake);
            } else if self
                .core
                .as_ref()
                .and_then(FileSync::next_due)
                .is_some_and(|due| due <= limit)
            {
                self.go_to_due();
            } else {
                self.now.wall =
                    WallTime(self.now.wall.0 + (limit - self.now.awake).as_millis() as i64);
                self.now.awake = limit;
                return ended;
            }
        }
        panic!("more than {STEP_GUARD} steps in {time:?}");
    }

    /// The first and the last steps of the case; equal pairs of steps in a row
    /// stand one time.
    pub fn last_steps(&self) -> String {
        let bare = |line: &String| {
            let (first, rest) = line.split_once(' ').unwrap_or(("", line));
            if first.ends_with('s') {
                rest.to_string()
            } else {
                line.clone()
            }
        };
        let mut steps: Vec<String> = Vec::new();
        let mut left_out = 0;
        for (i, line) in self.trace.iter().enumerate() {
            if i >= 4
                && (1..=4).any(|k| {
                    i >= 2 * k
                        && (0..k).all(|j| bare(&self.trace[i - j]) == bare(&self.trace[i - j - k]))
                })
            {
                left_out += 1;
                continue;
            }
            if left_out > 0 {
                steps.push(format!("  .. {left_out} steps that repeat"));
                left_out = 0;
            }
            steps.push(line.clone());
        }
        if left_out > 0 {
            steps.push(format!("  .. {left_out} steps that repeat"));
        }
        steps.join("\n")
    }

    /// A notice says that nobody can read a file, and now everybody can: only
    /// the next look of the core finds that.
    fn told_file_can_be_read(&self) -> bool {
        let disk = &self.disk;
        let fails = disk.page_unreadable || disk.part_unreadable || disk.not_still;
        let readable = |file: &str| {
            self.hung.is_empty()
                && !fails
                && !disk.folder_gone
                && !disk.is_closed(file)
                && disk.text(file).is_some()
        };
        let core = self.core.as_ref();
        core.is_some_and(|core| tells_unread(&core.notices(), readable))
    }

    /// Everything that can happen happens, with no fault, until the core is
    /// at rest. `false`: a call hangs, and the core did not come to rest
    /// without its end in [`HANG_LIMIT`]. Panics when the core is not at rest
    /// and nothing can happen.
    pub fn settle(&mut self) -> bool {
        let from = self.now.awake;
        let limit = from + HANG_LIMIT;
        while !self.parked.is_empty() {
            self.end_late(0);
        }
        for _ in 0..STEP_GUARD {
            if !self.inbox.is_empty() {
                self.deliver(0, false);
            } else if let Some(&id) = self.free_ids().first() {
                self.release(id, Fault::None);
            } else if self.core.as_ref().is_some_and(FileSync::at_rest)
                && !self.told_file_can_be_read()
            {
                assert!(
                    self.running.len() <= self.hung.len(),
                    "the core is at rest while an effect runs"
                );
                return true;
            } else if self.held_back()
                && self.emptied_without_record()
                && planted_faults::fault!(
                    "holon-file-sync::world-an-empty-new-file-is-held-back-at-a-rest",
                    true,
                    false
                )
            {
                self.new_empty_page = true;
                self.counts.add(NEW_EMPTY_PAGE);
            } else if !self.hung.is_empty() && self.now.awake > limit {
                return false;
            } else if self.now.awake > from + LONGEST_REST {
                assert!(
                    !self.held_back(),
                    "no rest: the world holds back the reads of the page, and nothing ends that\n{}",
                    self.last_steps()
                );
                panic!(
                    "no rest in {LONGEST_REST:?}, because of {:?}; notices {:?}\n{}",
                    self.core.as_ref().and_then(FileSync::not_at_rest),
                    self.core.as_ref().map(FileSync::notices),
                    self.last_steps()
                );
            } else if !self.go_to_due() {
                if !self.hung.is_empty() {
                    return false;
                }
                panic!(
                    "not at rest, and nothing can happen: no call can end, no event waits, no due time; \
                     {} calls held back, notices {:?}\n{}",
                    self.hub.open_ids().len(),
                    self.core.as_ref().map(FileSync::notices),
                    self.last_steps()
                );
            }
        }
        panic!(
            "no rest after {STEP_GUARD} steps, because of {:?}; notices {:?}\n{}",
            self.core.as_ref().and_then(FileSync::not_at_rest),
            self.core.as_ref().map(FileSync::notices),
            self.last_steps()
        );
    }
}

/// A notice says that a file cannot be read, which `readable` can.
fn tells_unread(notices: &[Notice], readable: impl Fn(&str) -> bool) -> bool {
    notices.iter().any(|n| match (&n.about, &n.what) {
        (About::File(file), What::CannotRead(_)) => readable(file.as_str()),
        _ => false,
    })
}

// All cases, not a PBT: what the notice is about, and if the file can be read.
#[test]
fn a_rest_waits_only_for_the_look_at_a_told_file_that_can_be_read() {
    let file = || About::File(FileKey::parse("page.outline").expect("a path"));
    let cannot = || What::CannotRead(holon_file_sync::types::Reason("the read failed".into()));
    for (about, what, can, waits) in [
        (file(), cannot(), true, true),
        (file(), cannot(), false, false),
        (About::Vault, cannot(), true, false),
        (file(), What::NotOnThisDisk, true, false),
    ] {
        let told = [Notice {
            about,
            what,
            question: None,
        }];
        assert_eq!(tells_unread(&told, |_| can), waits, "{told:?} {can}");
    }
}

thread_local! {
    /// The steps of the case that panicked in this thread.
    pub static STEPS_AT_PANIC: RefCell<String> = const { RefCell::new(String::new()) };
}

impl Drop for World<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            STEPS_AT_PANIC.set(self.last_steps());
        }
    }
}

/// After this time the core gives a listing up and asks for a new one.
const LIST_LIMIT: Duration = Duration::from_secs(600);

/// After this time the core gives a job up.
const JOB_LIMIT: Duration = Duration::from_secs(600);

/// The words of the text of a write that the page has and the saved store
/// lacks.
fn lacks_saved(
    text: &BTreeSet<String>,
    page: &BTreeSet<String>,
    saved: &BTreeSet<String>,
) -> BTreeSet<String> {
    text.iter()
        .filter(|w| page.contains(*w) && !saved.contains(*w))
        .cloned()
        .collect()
}

/// Takes the lines out of `lines` that the written `text` lacks. The words of
/// those that the store still has with the text of the bring-back: the last
/// sync lacks a line of the store. A line that the store lost keeps its excuse.
fn lines_written_without(
    lines: &mut BTreeMap<EntityUri, (BTreeSet<String>, String)>,
    text: &str,
    store: &Rows,
) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    lines.retain(|id, (line, back)| {
        let kept = has_id(text, id.id());
        if !kept && store.has(id) && store.text_of(id) == back.as_str() {
            words.extend(line.iter().cloned());
        }
        kept
    });
    words
}

#[test]
fn a_write_ends_only_the_lines_that_it_lacks_and_the_store_has() {
    let page = super::case::page_id();
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    let store = |lines: &str| Rows::of_text(&text(lines), &page).unwrap();
    let line = |id: &str, word: &str| {
        let words = BTreeSet::from([word.to_string()]);
        (EntityUri::block(id), (words, word.to_string()))
    };
    let written = text("- w2 <<l2>>\n");
    for (now, ended) in [
        // A write without the line lands while the store has it: strict.
        ("- w1 <<l1>>\n- w2 <<l2>>\n", vec!["w1"]),
        // It lands after the take-in deleted it: excused.
        ("- w2 <<l2>>\n", vec![]),
        // The store has the line with another text.
        ("- w9 <<l1>>\n- w2 <<l2>>\n", vec![]),
    ] {
        let mut lines = BTreeMap::from([line("l1", "w1"), line("l2", "w2")]);
        let words = lines_written_without(&mut lines, &written, &store(now));
        let ended: BTreeSet<String> = ended.into_iter().map(String::from).collect();
        assert_eq!(words, ended, "{now}");
        assert_eq!(lines.keys().collect::<Vec<_>>(), [&EntityUri::block("l2")]);
    }
}

/// The lines of `saved` in which nobody typed and that are as `hung_write`,
/// the text of a write whose end hangs, left them: to the core the file shows
/// its own text.
fn hung_lines(hung_write: Option<&str>, saved: &str, typed: &BTreeSet<String>) -> String {
    let Some(text) = hung_write else {
        return String::new();
    };
    let written = line_values(text);
    line_values(saved)
        .into_iter()
        .filter(|line| !typed.contains(&line.0) && written.contains(line))
        .map(|(_, value)| format!("{value}\n"))
        .collect()
}

/// (typed in the line or not) x (the line as the write left it or not) x
/// (the write hangs with its text in the file, or not): the whole input space.
#[test]
fn only_an_untyped_line_as_the_hung_write_left_it_is_known() {
    let words = |t: &str| super::oracle::words_in(t);
    let written = "- w1 <<l1>>\n- w2 <<l2>>\n";
    for form in 0..8 {
        let [typed_in, as_written, hangs] = [1, 2, 4].map(|bit| form & bit != 0);
        let saved = if as_written {
            "- w1 <<l1>>\n"
        } else {
            "- w5 <<l1>>\n"
        };
        let typed: BTreeSet<_> = typed_in.then(|| "<<l1>>".to_string()).into_iter().collect();
        let known = words(&hung_lines(hangs.then_some(written), saved, &typed));
        let want = !typed_in && as_written && hangs;
        assert_eq!(
            known.contains("w1"),
            want,
            "typed {typed_in}, as written {as_written}, hangs {hangs}"
        );
        assert!(known.is_subset(&words("w1")), "{known:?}");
    }
}

/// The opposite of the excuse "only a save before it had": the word came into
/// the store after the last save, and no save from before the write has it.
#[test]
fn a_word_that_no_save_had_before_its_write_is_named() {
    let words = |t: &str| super::oracle::words_in(t);
    let lacks = lacks_saved(&words("w1 w4"), &words("w1 w4 w5"), &words("w1"));
    assert_eq!(lacks, words("w4"));
    assert!(
        lacks.is_subset(&words("w1 w4")),
        "a save before the write had it"
    );
    assert!(
        !lacks.is_subset(&words("w1")),
        "no save before the write had it"
    );
}

pub fn job_name(job: &Job) -> &'static str {
    match job {
        Job::TakeIn(_) => "TakeIn",
        Job::TakeSlot(_) => "TakeSlot",
        Job::WriteOut(_) => "WriteOut",
        Job::PageLost(_) => "PageLost",
        Job::Answer(..) => "Answer",
    }
}

pub fn names_page(text: &str) -> bool {
    super::format::read_outline(text).is_ok_and(|o| o.page.as_deref() == Some("p1"))
}

/// Is the old text of a slot row the one with which the file came off?
/// `taken`: a take-in changed the row. `on_disk`: the file came off with it.
fn still_the_first_text(taken: bool, on_disk: bool) -> bool {
    !taken || on_disk
}

/// The four forms are the whole input space.
#[test]
fn a_text_that_a_take_in_put_into_the_slot_row_did_not_come_off() {
    let first: Vec<_> = (0..4)
        .map(|n| (n & 1 > 0, n & 2 > 0))
        .filter(|(taken, on_disk)| still_the_first_text(*taken, *on_disk))
        .collect();
    assert_eq!(first, [(false, false), (false, true), (true, true)]);
}

/// Does a line that Holon deleted need a notice when it comes back?
/// `in_doubt`: the text of a take-in without a known end has it without an id.
fn deletion_needs_notice(mark_forgotten: bool, in_last_sync: bool, in_doubt: bool) -> bool {
    in_doubt && !in_last_sync && !mark_forgotten
}

/// The eight forms are the whole input space.
#[test]
fn only_a_line_in_doubt_with_its_mark_needs_a_notice() {
    let need: Vec<_> = (0..8)
        .map(|n| (n & 1 > 0, n & 2 > 0, n & 4 > 0))
        .filter(|(f, s, d)| deletion_needs_notice(*f, *s, *d))
        .collect();
    assert_eq!(need, [(false, false, true)]);
}

/// The rows that are owed after the reply to the Apply of a take-in. An Apply
/// that the store refuses for ever changed nothing, so an older debt stays.
fn owed_after(
    older: Option<(u64, String)>,
    reply: &Reply,
    this: (u64, String),
) -> Option<(u64, String)> {
    match reply {
        Reply::Apply(Ok(Applied::Never(_))) | Reply::ApplyDecided(Ok(Some(Applied::Never(_)))) => {
            older
        }
        // The store wrote nothing.
        Reply::Apply(Ok(Applied::Stale(_))) | Reply::ApplyDecided(Ok(Some(Applied::Stale(_))))
            if planted_faults::fault!(
                "holon-file-sync::judge-an-apply-that-wrote-nothing-owes-its-rows",
                true,
                false
            ) =>
        {
            older
        }
        _ => Some(this),
    }
}

/// A call of an answer job that ended with a fault, or found no folder: the
/// job changed nothing, so a crash after it forgets the answer.
fn answer_call_did_nothing(fault: Fault, folder_gone: bool) -> bool {
    matches!(fault, Fault::Before | Fault::After | Fault::Never) || folder_gone
}

/// Every end of a call, with and without the folder: the whole input space.
#[test]
fn only_a_call_that_ends_well_with_the_folder_there_counts_for_an_answer() {
    let faults = [
        Fault::None,
        Fault::Before,
        Fault::After,
        Fault::Never,
        Fault::Hang,
        Fault::Late,
    ];
    for fault in faults {
        for folder_gone in [false, true] {
            let ends_well = matches!(fault, Fault::None | Fault::Hang | Fault::Late);
            assert_eq!(
                answer_call_did_nothing(fault, folder_gone),
                folder_gone || !ends_well,
                "{fault:?}, folder gone {folder_gone}"
            );
        }
    }
}

/// Each end of an Apply, with an older debt and without one: the whole input
/// space, so no random cases.
#[test]
fn only_an_apply_that_can_have_landed_owes_rows() {
    let page = super::case::page_id();
    let ends = || {
        [
            Ok(Applied::Done(ChangeNo(1))),
            Ok(Applied::Stale(vec![page.clone()])),
            Ok(Applied::Never(StoreRefusal::Cycle(page.clone()))),
            Err(EndNotKnown("the call did not answer".into())),
        ]
    };
    let replies: Vec<(bool, Reply)> = ends()
        .into_iter()
        .map(|end| {
            (
                matches!(end, Ok(Applied::Never(_) | Applied::Stale(_))),
                Reply::Apply(end),
            )
        })
        .chain(ends().into_iter().map(|end| {
            let nothing = matches!(end, Ok(Applied::Never(_) | Applied::Stale(_)));
            (nothing, Reply::ApplyDecided(end.map(Some)))
        }))
        .chain([(false, Reply::ApplyDecided(Ok(None)))])
        .collect();
    let this = (2, "this".to_string());
    for older in [None, Some((1, "older".to_string()))] {
        for (n, (nothing, reply)) in replies.iter().enumerate() {
            let want = if *nothing {
                older.clone()
            } else {
                Some(this.clone())
            };
            assert_eq!(
                owed_after(older.clone(), reply, this.clone()),
                want,
                "reply {n}, older {older:?}"
            );
        }
    }
}

fn never_lost(old: &str, off: &str, saved: &str) -> Vec<String> {
    let lines = line_values(old);
    let saved = line_values(saved);
    let off = line_values(off);
    let again = lines.intersection(&saved).cloned();
    let lacked = |(name, _): &(String, String)| !off.iter().any(|(there, _)| there == name);
    again.filter(lacked).map(|(_, line)| line).collect()
}

#[test]
fn a_line_was_never_lost_only_when_its_slot_lacked_it_and_has_its_old_text() {
    let page = |line: &str| format!("#+ID: p1\n#+TITLE: page\n- a <<l1>>\n{line}");
    let old = page("- w1 <<l2>>\n");
    for (off, saved, kept) in [
        ("", "- w1 <<l2>>\n", true),
        ("- w3 <<l2>>\n", "- w1 <<l2>>\n", false),
        ("", "- w4 <<l2>>\n", false),
        ("", "", false),
    ] {
        let lines = never_lost(&old, &page(off), &page(saved));
        assert_eq!(
            lines.iter().any(|l| l.contains("w1")),
            kept,
            "{off} {saved}"
        );
    }
}
