//! Fixed cases for rules that no other fixed case can see broken, and the
//! steps that only they need.

use std::collections::BTreeSet;
use std::time::Duration;

use holon_api::Block;
use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_file_sync::Event;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::Question;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Overruled;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoredBlock;

use super::calls::Kind;
use super::case::Action;
use super::case::Case;
use super::case::Expect;
use super::case::FILE;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::Fault;
use super::disk::SLOT_FOLDER;
use super::driver::Outside;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::editors::page_lines;
use super::format::SHOWN;
use super::format::is_org;
use super::format::root;
use super::format::shown_in_part;
use super::notices::gone_with_news;
use super::oracle::Side;
use super::oracle::Why;
use super::oracle::copied_words;
use super::oracle::hidden_values;
use super::oracle::store_full;
use super::oracle::store_lines;
use super::oracle::store_words;
use super::oracle::text_lines;
use super::oracle::words_in;
use super::page_deleted::PageEnd;
use super::property::Start;
use super::property::Want;
use super::sides::Rows;
use super::store::DAMAGE;

#[derive(Debug, Clone)]
pub enum Extra {
    /// The deletion before this step needs a notice when the line comes back.
    DeletionNoted(bool),
    /// On a disk without an exchange of names the first part of a page ends
    /// behind this text of this line of the file.
    PartEnds { line: usize, behind: &'static str },
    /// From now on the disk has no exchange of names, and the first part of a
    /// page has so many bytes.
    PartBytes(usize),
    /// Holon puts a letter of more than one byte at the end of a line.
    Letter { at: usize },
    /// For so many seconds a program writes a new text into its open file, and
    /// a write of Holon runs at each look at that file.
    StreamBesideWrites {
        buffer: usize,
        at: usize,
        seconds: usize,
    },
    /// The step takes at most this time.
    Within { ms: i64, step: Box<Action> },
    /// A program writes into its open file each 0.5 s, each time a new text.
    /// A text of it is taken in while the program still writes.
    Stream {
        buffer: usize,
        at: usize,
        times: usize,
    },
    /// The file that the program holds open still has a name.
    HoldsFile { buffer: usize },
    /// Org has no input for this case: it shows each text value in full, and
    /// the world does not open a page whose last drawer is cut.
    OnlyOutline,
    /// The line of the page has one of these texts, as the file shows it.
    LineIsOneOf {
        at: usize,
        texts: &'static [&'static str],
    },
    /// The oldest parked call ends good, and its job starts no change.
    LateJobStops,
    /// Holon edits while the next change of the store is on its way.
    EditDuringApply { at: usize },
    /// Slots were taken in at most so often since the start of the case.
    SlotsTakenAtMost(u64),
    /// The rows of the last text that was taken in were followed.
    RowsFollowed,
    /// The world goes on for this time, without a fault.
    Pass { ms: u64 },
    /// So many different answers wait for their job.
    AnswersWait(usize),
    /// The question counts as answered, and nothing was done: a person sees
    /// that the answer had no effect.
    AnswerInVain,
    /// The page is cut in a letter: one refusal of its text, with a question.
    CutAsked,
    /// The saved mark of a text permits a notice about the life of this line,
    /// or not.
    MarkExcuses(&'static str, bool),
    /// The case counted this up to now, or not.
    Counted(&'static str, bool),
    /// Outline has no input for this case.
    OnlyOrg,
    /// No notice asks a question.
    NoQuestion,
    /// The world counts a take-in since the last start as a base, or none.
    BaseTaken(bool),
    /// The saved store has each change of the store.
    StoreSaved,
    /// A notice tells that the records are not saved.
    ToldNotSaved,
    /// A listing fails, and this is the only trouble that a notice tells.
    OnlyCannotRead,
    /// A notice about the file of the page asks a question.
    Asks,
    /// The text of this line goes from the store and from the page, and no
    /// person did it.
    TextLost { at: usize },
    /// Holon makes a line with the text of this line, above or below it.
    HolonSame { at: usize, above: bool },
    /// Each remembered line with the text `from` has the text `to` now.
    TextIs {
        from: &'static str,
        to: &'static str,
    },
    /// The person accepts that the page is empty; its question must stand.
    AcceptEmpty,
    /// The page has so many lines in the store and in the file.
    Lines(usize),
    /// The next look at a slot ends so, if there is one.
    Look(Fault),
    /// The person puts these lines into the buffer in place of the old ones.
    Text { buffer: usize, lines: &'static str },
    /// Another file stands at the path of the page, which has no file. No
    /// listing shows it, and with `look: false` a look does not either.
    /// `page`: it has the text of another page.
    OtherFile { look: bool, page: bool },
    /// The one notice says why the page has no file: a look shows a text that
    /// is no page, or another page, or only the write met the file. The core is
    /// at rest.
    NoPathTold,
    /// The lines of the page in the store are remembered, each with its values.
    RememberLines,
    /// A notice at the page tells now, with the reason of the port, that the
    /// text of a slot did not come back into it.
    SlotTextTold,
    /// Removals of slots run until the text of this buffer is off its slot, and
    /// the removal did not end.
    SlotAside { buffer: usize },
    /// The program of this buffer saves into its slot when the removal of the
    /// slot has begun and has not read the text yet.
    SaveAtRemoval { buffer: usize, same_stamp: bool },
    /// Each remembered line has its text and its values still, by its id.
    LinesStand,
    /// The remembered line with this text is gone, by its id. The others can
    /// still stand.
    LineGone(&'static str),
    /// A line in the store and in the file has this word, or a kept copy has
    /// it.
    WordKept(&'static str),
    /// Why this word may be lost.
    Excused(&'static str, Option<Why>),
    /// There is one kept copy, and it has this word.
    OneCopy(&'static str),
    /// The file lacks lines that it never had together with the store: the
    /// lines of the store are expected at rest, not those of the file.
    StoreLinesStay,
    /// So many jobs of each kind start in this time at most.
    JobsWithin { ms: u64, most: u64 },
    /// The remembered lines stand in the same order still.
    OrderStands,
    /// A file of the slot folder that a notice names has this word.
    WaitsInSlot(&'static str),
    /// A notice says that a text waits in a slot.
    SlotIsTold,
    /// Each remembered line is below the same line still, by the ids.
    ParentsStand,
    /// If the page came to rest with the places of the text in the file, the
    /// judge of the places would find it wrong, or right.
    RestAsFileIsWrong(bool),
    /// The buffer has no text at all.
    Blank { buffer: usize },
    /// The page is in no store, and its file and its record are gone.
    PageGone,
    /// There is this of the page.
    PageIs(PageEnd),
    /// The file of the deleted page stays, and a notice tells why: a try that
    /// failed, or a disk that refuses.
    RemovalNotDone { now: bool },
    /// The file that the program holds open is the page.
    HoldsPage { buffer: usize },
    /// The title of the page in the store.
    TitleIs(&'static str),
    /// The person puts `new` in the place of `old`, which the buffer has.
    Replace {
        buffer: usize,
        old: &'static str,
        new: &'static str,
    },
    /// The file of the page has this text.
    FileHas(&'static str),
    /// The program types the title that the page has in Holon now.
    SameTitle { buffer: usize },
    /// A read of a slot told the core each word that stands only in a slot, and
    /// there is one.
    SlotWordsRead,
    /// The folder of the vault is gone, and only this is told, beside a text
    /// that waits in a slot.
    OnlyVaultNotThere,
    /// The folder of the vault is there again.
    FolderBack,
    /// The next start cannot read the row of the slot that has the text of this
    /// buffer.
    CutSlotRow { buffer: usize },
    /// One notice names the line of the page that cannot be read.
    ToldDamaged,
    /// A notice says that a file or a slot cannot be read.
    ToldCannotRead,
    /// So many lines have a shown field that a line shows only in part.
    ShownInPart(usize),
    /// An answer on versions from before an edit changes neither side, and the
    /// question stands.
    LateAnswer { pick: usize },
    /// From now on the disk has no exchange of names.
    NoSwap,
    /// The user reads the notice of a line that shows this.
    Reads(What),
    /// The user closes the notice that they read.
    ClosesRead,
    /// No notice tells a failure of a call.
    NoFailureTold,
    /// A person deletes the file of the slot that has the text of this buffer.
    DeleteSlot { buffer: usize },
    /// Nobody looks at the deleted slot in this time.
    SlotLeftAlone { ms: u64 },
    /// The core looks at each slot at most so many times in this time.
    SlotLooksWithin { ms: u64, most: u64 },
    /// For this time each call of these kinds ends good, but only so many
    /// milliseconds after its start. At most so many of them end.
    Slow {
        calls: &'static [(Kind, u64)],
        ms: u64,
        most: usize,
    },
    /// The core is at rest, and no notice tells a failure of a call.
    RestsWithoutFailure,
    /// A notice tells a failure of a call.
    FailureTold,
    /// These words are in the store, and those are in the file of the page.
    WordsStand {
        store: &'static [&'static str],
        file: &'static [&'static str],
    },
    /// The port says that it watches the folder of the vault, or not any more.
    Watching(bool),
    /// The disk refused a write of the page, and a notice says so.
    ToldDiskRefuses,
    /// No notice stands.
    NoNotice,
    /// From now on a save that waits so long for its turn ends with an error.
    WaitingSavesFail { ms: u64 },
    /// The feed of the store begins again.
    FeedAgain,
    /// Holon makes a second page, p2.
    SecondPage,
    /// A program makes a file with the text of the page at its path.
    FileText { cut: bool },
    /// A notice says that the file or its folder cannot be read.
    CannotReadTold,
    /// The page is damaged, and the slots of both buffers have a text that the
    /// store lacks. The slot of `older` was saved last.
    SlotsWait { older: usize, newer: usize },
    /// Holon deletes the page, and the world remembers what it had then.
    DeleteSeen,
    /// The process ends, for a case of [`super::late_deletion`].
    StopSeen,
    /// With why Holon cannot know what the store had.
    DeletedAsRuled(super::late_deletion::Text, Option<&'static str>),
    /// From now on nobody can read the file of the page.
    PageUnreadable,
    /// The file of the page can be read again.
    PageReadable,
    /// Each call that hangs ends now, with what it saw before.
    HungEnds,
    /// The same program takes this file away.
    FileTextGoes,
    /// A person takes the synced file of the page away.
    FileAway,
    /// The file that went stands at its path again, with its old text.
    FileAgain,
    /// This count of the world stands at so many lines since the start of the
    /// case.
    HiddenBack {
        lines: u64,
        count: &'static str,
        way: &'static str,
    },
    /// So many files name this page.
    FilesOf { page: &'static str, files: usize },
}

const FILE_WENT: &str = "a person takes the file of the page away or puts it back";

impl Case<'_> {
    fn taken_from_the_stream(&mut self, before: &BTreeSet<String>, ms: usize) {
        let now = store_words(&self.world.store, &page_id());
        let taken = now
            .difference(before)
            .any(|w| self.ledger.words[w].side == Side::Editor);
        if !taken {
            self.world.violations.push(format!(
                "a program writes into a slot for {ms} ms, and none of its texts is taken in"
            ));
        }
    }

    /// `false`: the step found nothing to do.
    pub fn extra(&mut self, extra: &Extra) -> bool {
        match *extra {
            Extra::PartEnds { line, behind } => self.world.disk.part_ends = Some((line, behind)),
            Extra::PartBytes(bytes) => {
                self.world.disk.no_swap = true;
                self.world.disk.part_bytes = Some(bytes);
            }
            Extra::Letter { at } => {
                let page = page_id();
                let old = Rows::of_store(&self.world.store, &page);
                let line = page_lines(&self.world.store, &page).swap_remove(at).block;
                let writes = [BlockWrite::SetField {
                    block: line.id,
                    field: BlockWriteField::Content,
                    value: Some(Value::String(format!("{}\u{e9}", line.content))),
                }];
                let landed = self.world.store.change(&[], &writes);
                assert!(matches!(landed, Applied::Done(_)));
                let new = Rows::of_store(&self.world.store, &page);
                self.sides.holon.change(&old, &new, &page, false);
                for buf in self.buffers.iter_mut().flatten() {
                    buf.holon_did(&old, &new);
                }
                self.world.take_told();
            }
            Extra::TextLost { at } => {
                let line = page_lines(&self.world.store, &page_id()).swap_remove(at);
                let old = Rows::of_store(&self.world.store, &page_id());
                let lost = [BlockWrite::SetField {
                    block: line.block.id.clone(),
                    field: BlockWriteField::Content,
                    value: Some(Value::String("x".into())),
                }];
                let landed = self.world.store.change(&[], &lost);
                assert!(matches!(landed, Applied::Done(_)));
                let new = Rows::of_store(&self.world.store, &page_id());
                self.sides.holon.change(&old, &new, &page_id(), false);
                self.world.take_told();
            }
            Extra::HolonSame { at, above } => {
                let page = page_id();
                let old = Rows::of_store(&self.world.store, &page);
                let line = page_lines(&self.world.store, &page).swap_remove(at);
                let after = if above {
                    line.place.after.clone()
                } else {
                    Some(line.block.id.clone())
                };
                let parent = line.place.parent.clone();
                let id = EntityUri::block(&format!("same{at}{above}"));
                let writes = [BlockWrite::Create {
                    block: Box::new(StoredBlock {
                        block: Block::new_text(id, parent.clone(), &line.block.content),
                        place: Place { parent, after },
                    }),
                    moved_from: None,
                }];
                let landed = self.world.store.change(&[], &writes);
                assert!(matches!(landed, Applied::Done(_)));
                let new = Rows::of_store(&self.world.store, &page);
                self.sides.holon.change(&old, &new, &page, false);
                for buf in self.buffers.iter_mut().flatten() {
                    buf.holon_did(&old, &new);
                }
                self.typed_holon = true;
                self.expect = None;
                self.world.take_told();
            }
            Extra::TextIs { from, to } => {
                let now = Rows::of_store(&self.world.store, &page_id()).values();
                for (id, _) in self.remembered.iter().filter(|(_, was)| was.0 == from) {
                    if now.get(id).is_none_or(|now| now.0 != to) {
                        self.world.violations.push(format!(
                            "{id} had {from:?} and wants {to:?}, now the page has {now:?}"
                        ));
                    }
                }
            }
            Extra::AcceptEmpty => {
                if let Err(e) = self.settle() {
                    self.world.violations.push(e);
                }
                let asked: Vec<_> = self
                    .world
                    .core
                    .as_ref()
                    .unwrap()
                    .notices()
                    .into_iter()
                    .filter_map(|n| n.question)
                    .collect();
                let pick =
                    |q: &Question| q.choices.iter().position(|c| *c == Choice::AcceptRemoval);
                match asked
                    .iter()
                    .enumerate()
                    .find_map(|(at, q)| Some((at, pick(q)?)))
                {
                    Some((at, pick)) => {
                        return self.act(&Action::Answer {
                            at,
                            pick,
                            agent: false,
                            old: false,
                        });
                    }
                    None => self.world.violations.push(format!(
                        "an emptied page asks no question, the file is now\n{}",
                        self.file_text()
                    )),
                }
            }
            Extra::StreamBesideWrites {
                buffer,
                at,
                seconds,
            } => {
                let before = store_words(&self.world.store, &page_id());
                for _ in 0..seconds {
                    self.world.pass(Duration::from_millis(900));
                    if !self.act(&typed(buffer, TextOp::Edit, at))
                        || !self.act(&late(buffer))
                        || !self.act(&holon(HolonOp::Edit, 0))
                        || !self.world.run_until(Kind::Change)
                    {
                        return false;
                    }
                    self.world.advance(Duration::from_millis(200));
                    self.world.go_to_due();
                    let looks: Vec<u64> = self.world.free_ids();
                    for id in looks {
                        if self.world.open_kind_of(id) == Kind::LookAtSlot {
                            self.world.release(id, Fault::None);
                        }
                    }
                    self.world.pass(Duration::ZERO);
                }
                self.taken_from_the_stream(&before, 1_100 * seconds);
            }
            Extra::Within { ms, ref step } => {
                let from = self.world.now.wall.0;
                let did = self.act(step);
                let took = self.world.now.wall.0 - from;
                if took > ms {
                    self.world
                        .violations
                        .push(format!("{step:?} took {took} ms, at most {ms} ms"));
                }
                return did;
            }
            Extra::Stream { buffer, at, times } => {
                let before = store_words(&self.world.store, &page_id());
                for _ in 0..times {
                    let (op, other) = (TextOp::Edit, 0);
                    if !self.act(&Action::Type {
                        buffer,
                        op,
                        at,
                        other,
                    }) || !self.act(&Action::Late { buffer })
                    {
                        return false;
                    }
                    self.world.pass(Duration::from_millis(500));
                }
                self.taken_from_the_stream(&before, 500 * times);
            }
            Extra::HoldsFile { buffer } => {
                let Some(buf) = self.buffers[buffer].as_ref() else {
                    return false;
                };
                if !self.world.disk.names.values().any(|i| *i == buf.inode) {
                    self.world.violations.push(format!(
                        "the file that buffer {buffer} holds open is gone: its next save is lost"
                    ));
                }
            }
            Extra::OnlyOutline | Extra::OnlyOrg => {}
            Extra::DeleteSeen => return self.delete_seen(),
            Extra::StopSeen => self.stop_seen(),
            Extra::DeletedAsRuled(text, doubt) => self.deleted_as_ruled(text, doubt),
            Extra::PageGone => {
                let end = self.page_end();
                if end != PageEnd::default() {
                    let v = format!("the page and its file must be gone: {end:?}");
                    self.world.violations.push(v);
                }
            }
            Extra::PageIs(want) => {
                let end = self.page_end();
                if end != want {
                    let v = format!("of the page there must be {want:?}, there is {end:?}");
                    self.world.violations.push(v);
                }
            }
            Extra::RemovalNotDone { now } => {
                if let Err(e) = self.check_removal_not_done(now) {
                    self.world.violations.push(e);
                }
            }
            Extra::HoldsPage { buffer } => {
                let held = self.buffers[buffer].as_ref().map(|buf| buf.inode);
                if held != self.world.disk.inode_of(FILE) {
                    self.world.violations.push(format!(
                        "buffer {buffer} holds {held:?} open, and this is not the page"
                    ));
                }
            }
            Extra::Counted(what, wanted) => {
                let times = self.world.counts.get(what);
                if (times > 0) != wanted {
                    self.world
                        .violations
                        .push(format!("counted {times} times, wanted {wanted}: {what}"));
                }
            }
            Extra::MarkExcuses(line, wanted) => {
                if self.marked_back.contains(&EntityUri::block(line)) != wanted {
                    self.world.violations.push(format!(
                        "a saved mark excuses {line}: wanted {wanted}, it has {:?}",
                        self.marked_back
                    ));
                }
            }
            Extra::LineIsOneOf { at, texts } => {
                let text =
                    super::format::shown_text(&page_lines(&self.world.store, &page_id())[at].block);
                if !texts.contains(&text.as_str()) {
                    self.world
                        .violations
                        .push(format!("line {at} is {text:?}, wanted one of {texts:?}"));
                }
            }
            Extra::LateJobStops => {
                if !self.act(&Action::EndLate { at: 0 }) {
                    return false;
                }
                let open = self.world.hub.open_ids();
                let kinds: Vec<Kind> = open
                    .into_iter()
                    .map(|id| self.world.open_kind_of(id))
                    .collect();
                let changes = [
                    Kind::Keep,
                    Kind::Save,
                    Kind::SaveRecords,
                    Kind::FreeSlot,
                    Kind::Change,
                    Kind::Apply,
                ];
                if kinds.iter().any(|kind| changes.contains(kind)) {
                    self.world
                        .violations
                        .push(format!("a job goes on after its time limit: {kinds:?}"));
                }
            }
            Extra::EditDuringApply { at } => {
                let Some(kind) = self.world.run_until_any(&[Kind::Apply, Kind::ApplyDecided])
                else {
                    return false;
                };
                return self.holon(HolonOp::Edit, at, 0)
                    && self.act(&Action::ReleaseKind {
                        kind,
                        fault: Fault::None,
                    });
            }
            Extra::SlotsTakenAtMost(most) => {
                let taken = self.world.counts.get("job TakeSlot");
                if taken > most {
                    self.world
                        .violations
                        .push(format!("{taken} times a slot was taken in, at most {most}"));
                }
            }
            Extra::Pass { ms } => self.world.pass(Duration::from_millis(ms)),
            Extra::AnswersWait(want) => {
                let waits = &self.world.answers_waiting;
                if waits.len() != want {
                    let told = format!("{want} answers wanted that wait: {waits:?}");
                    self.world.violations.push(told);
                }
            }
            Extra::DeletionNoted(want) => {
                let noted = !self.world.pasted_deleted.is_empty();
                if noted != want {
                    self.world.violations.push(format!(
                        "a deletion that needs a notice: {noted}, not {want}"
                    ));
                }
            }
            Extra::Lines(want) => {
                let file = self
                    .world
                    .disk
                    .text(FILE)
                    .and_then(|text| text_lines(text).ok());
                let file = file.map(|lines| lines.len());
                let store = page_lines(&self.world.store, &page_id()).len();
                if (file, store) != (Some(want), want) {
                    self.world.violations.push(format!(
                        "{want} lines wanted: the file has {file:?}, the store {store}\n{}",
                        self.file_text()
                    ));
                }
            }
            Extra::Look(fault) => {
                let looked = self.act(&Action::ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault,
                });
                self.world
                    .counts
                    .add(format!("a look after a stop before the exchange: {looked}"));
            }
            Extra::Text { buffer, lines } => {
                let buf = self.buffers[buffer].as_mut().unwrap();
                buf.undo = Some(buf.edit(format!("#+ID: p1\n#+TITLE: page\n{lines}")));
            }
            Extra::SlotTextTold => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let aside = self.world.disk.left_aside();
                let told = |slot| {
                    let SlotName(slot) = slot;
                    let why = |n: &Notice| matches!(&n.what, What::WriteWaits(why) if why.0.contains(&format!("{slot}.going")));
                    notices
                        .iter()
                        .any(|n| n.about == About::Page(page_id()) && why(n))
                };
                if aside.is_empty() || !aside.iter().all(|(slot, _)| told(slot.clone())) {
                    self.world
                        .violations
                        .push(format!("off their slots: {aside:?}, told: {notices:?}"));
                }
            }
            Extra::SlotAside { buffer } => {
                let inode = self.buffers[buffer].as_ref().unwrap().inode;
                for _ in 0..8 {
                    if self.world.disk.is_aside(inode) {
                        return true;
                    }
                    self.act(&release(Kind::RemoveSlot));
                }
                self.world
                    .violations
                    .push("no removal took the text of the buffer off its slot".into());
            }
            Extra::SaveAtRemoval { buffer, same_stamp } => {
                let inode = self.buffers[buffer].as_ref().unwrap().inode;
                let slot = (self.world.disk.names.iter())
                    .find(|(name, i)| **i == inode && name.starts_with(SLOT_FOLDER))
                    .map(|(name, _)| name.clone());
                let open = self.world.run_until(Kind::RemoveSlot);
                let Some(slot) = slot.filter(|_| open) else {
                    self.world
                        .violations
                        .push("no removal of a slot began".into());
                    return true;
                };
                let old = self.world.disk.shown(&slot).unwrap();
                self.act(&late(buffer));
                if same_stamp {
                    self.world.disk.set_time(inode, old.stamp.modified_ns);
                }
                let now = self.world.disk.shown(&slot).unwrap();
                if now.text == old.text || (now.stamp == old.stamp) != same_stamp {
                    self.world
                        .violations
                        .push(format!("not the wanted save: {old:?}, then {now:?}"));
                }
            }
            Extra::RememberLines => {
                let rows = Rows::of_store(&self.world.store, &page_id());
                (self.remembered, self.remembered_parents) = (rows.values(), rows.parents());
                self.remembered_order = rows.in_order().to_vec();
            }
            Extra::LineGone(text) => {
                let now = Rows::of_store(&self.world.store, &page_id());
                let gone: Vec<_> = self
                    .remembered
                    .extract_if(.., |_, was| was.0 == text)
                    .map(|(id, _)| id)
                    .collect();
                if gone.len() != 1 || now.has(&gone[0]) {
                    self.world.violations.push(format!(
                        "{gone:?} had {text:?} and must be gone, now the page has {now:?}"
                    ));
                }
            }
            Extra::WordKept(word) => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let copied = copied_words(&self.world.disk, &notices, &self.told_copies);
                let both = store_words(&self.world.store, &page_id()).contains(word)
                    && words_in(&self.file_text()).contains(word);
                if !both && !copied.contains(word) {
                    self.world.violations.push(format!(
                        "{word} is on no page and in no kept copy, the file is\n{}",
                        self.file_text()
                    ));
                }
            }
            Extra::Excused(word, wanted) => {
                let why = self.ledger.words[word].excused;
                if why != wanted {
                    self.world
                        .violations
                        .push(format!("{word} may be lost: {why:?}, wanted {wanted:?}"));
                }
            }
            Extra::OneCopy(word) => {
                let disk = &self.world.disk;
                let copies: Vec<_> = disk
                    .names
                    .keys()
                    .filter(|name| name.contains(".kept-"))
                    .collect();
                if copies.len() != 1 || !words_in(disk.text(copies[0]).unwrap()).contains(word) {
                    self.world.violations.push(format!(
                        "one kept copy with {word} wanted, there are {copies:?}"
                    ));
                }
            }
            Extra::StoreLinesStay => {
                self.expect = Some(Expect::File(store_lines(&self.world.store, &page_id())));
                self.older_extra.clear();
            }
            Extra::ParentsStand => {
                let now = Rows::of_store(&self.world.store, &page_id()).parents();
                if let Some((id, was)) = self
                    .remembered_parents
                    .iter()
                    .find(|(id, was)| now.get(id) != Some(was))
                {
                    self.world
                        .violations
                        .push(format!("{id} was below {was:?}, now the page has {now:?}"));
                }
            }
            Extra::RestAsFileIsWrong(wrong) => {
                let page = page_id();
                let rest = Rows::of_text(&self.file_text(), &page).expect("a page");
                let places = &self.sides.places;
                let found = match places.not_judged {
                    Some(why) => Ok(why.to_string()),
                    None => places
                        .check(&rest, &page)
                        .map(|counts| format!("{counts:?}")),
                };
                if found.is_err() != wrong {
                    self.world.violations.push(format!(
                        "a rest with the places of the file is wrong: {wrong} wanted, judged {found:?}\n{places:?}"
                    ));
                }
            }
            Extra::JobsWithin { ms, most } => {
                let jobs = |case: &Self| {
                    let mut counts = case.world.counts.0.clone();
                    counts.retain(|what, _| what.starts_with("job "));
                    counts
                };
                let before = jobs(self);
                self.world.pass(Duration::from_millis(ms));
                for (what, n) in jobs(self) {
                    let started = n - before.get(&what).copied().unwrap_or(0);
                    if started > most {
                        self.world.violations.push(format!(
                            "{what} starts {started} times in {ms} ms, at most {most}"
                        ));
                    }
                }
            }
            Extra::OrderStands => {
                let rows = Rows::of_store(&self.world.store, &page_id());
                let was = &self.remembered_order;
                let now: Vec<_> = rows
                    .in_order()
                    .iter()
                    .filter(|id| was.contains(id))
                    .cloned()
                    .collect();
                if now != *was {
                    self.world
                        .violations
                        .push(format!("the order was {was:?}, now it is {now:?}"));
                }
            }
            Extra::SlotIsTold => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices
                    .iter()
                    .any(|n| matches!(n.what, What::TextWaitsInSlot(_)))
                {
                    self.world.violations.push(format!(
                        "a text waits in a slot, and no notice says it: {notices:?}"
                    ));
                }
            }
            Extra::WaitsInSlot(word) => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !self.world.disk.waiting_words(&notices).contains(word) {
                    self.world.violations.push(format!(
                        "{word} waits in no slot that a notice names: {notices:?}"
                    ));
                }
            }
            Extra::Blank { buffer } => {
                let buf = self.buffers[buffer].as_mut().unwrap();
                buf.undo = Some(buf.edit(String::new()));
            }
            Extra::Replace { buffer, old, new } => {
                let buf = self.buffers[buffer].as_mut().unwrap();
                assert!(buf.text.contains(old), "{old:?} is not in\n{}", buf.text);
                buf.undo = Some(buf.edit(buf.text.replacen(old, new, 1)));
            }
            Extra::FileHas(part) => {
                let text = self.file_text();
                if !text.contains(part) {
                    self.world
                        .violations
                        .push(format!("{part:?} is not in the file\n{text}"));
                }
            }
            Extra::SameTitle { buffer } => {
                let title =
                    super::format::shown_title(&self.world.store.mem.subtree(&page_id())[0].block);
                let word = title.strip_prefix("page ").expect("Holon set the title");
                let buf = self.buffers[buffer].as_mut().unwrap();
                let text = super::editors::edit_text(&buf.text, TextOp::Title, 0, 0, word);
                buf.undo = Some(buf.edit(text.unwrap()));
            }
            Extra::TitleIs(want) => {
                let title =
                    super::format::shown_title(&self.world.store.mem.subtree(&page_id())[0].block);
                if title != want {
                    self.world
                        .violations
                        .push(format!("the title is {title:?}, wanted {want:?}"));
                }
            }
            Extra::OnlyVaultNotThere => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let gone = notices
                    .iter()
                    .filter(|n| n.what == What::VaultNotThere)
                    .count();
                let trouble = |n: &&Notice| {
                    matches!(
                        n.what,
                        What::CannotRead(_) | What::WriteWaits(_) | What::RecordNotSaved(_)
                    )
                };
                if gone != 1 || notices.iter().any(|n| trouble(&n)) {
                    self.world.violations.push(format!(
                        "the folder of the vault is gone, the notices are {notices:?}"
                    ));
                }
            }
            Extra::FolderBack => {
                (self.world.disk.folder_gone, self.world.back_unlisted) = (false, true)
            }
            Extra::NoSwap => self.world.disk.no_swap = true,
            Extra::Reads(ref what) => {
                let notices = self.world.core.as_ref().unwrap().notices();
                self.read_notice = notices
                    .iter()
                    .find(|n| n.what == *what && matches!(n.about, About::Line(_)))
                    .cloned();
                if self.read_notice.is_none() {
                    self.world
                        .violations
                        .push(format!("no line has {what:?}, the notices are {notices:?}"));
                }
            }
            Extra::ClosesRead => {
                let read = self
                    .read_notice
                    .take()
                    .expect("the case reads a notice first");
                self.close_notice(read);
            }
            Extra::NoFailureTold => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if notices
                    .iter()
                    .any(|n| matches!(n.what, What::CannotRead(_) | What::WriteWaits(_)))
                {
                    self.world.violations.push(format!(
                        "nothing failed since the folder is back, the notices are {notices:?}"
                    ));
                }
            }
            Extra::DeleteSlot { buffer } => {
                let inode = self.buffers[buffer].as_ref().unwrap().inode;
                let slot = self
                    .world
                    .disk
                    .names
                    .iter()
                    .find(|(_, i)| **i == inode)
                    .unwrap()
                    .0
                    .clone();
                assert!(slot.starts_with(SLOT_FOLDER), "{slot} is no slot");
                self.world.disk.remove(&slot);
                self.deleted_slot = Some(slot);
            }
            Extra::SlotLeftAlone { ms } => {
                let slot = self
                    .deleted_slot
                    .clone()
                    .expect("the case deletes a slot first");
                let looks = |case: &Self| case.world.slot_looks.get(&slot).copied().unwrap_or(0);
                let before = looks(self);
                self.world.pass(Duration::from_millis(ms));
                if looks(self) != before {
                    self.world.violations.push(format!(
                        "{slot} went and is looked at {} times more",
                        looks(self) - before
                    ));
                }
            }
            Extra::SlotLooksWithin { ms, most } => {
                let before = self.world.slot_looks.clone();
                self.world.pass(Duration::from_millis(ms));
                for (slot, n) in &self.world.slot_looks {
                    let looks = n - before.get(slot).copied().unwrap_or(0);
                    if looks > most {
                        self.world.violations.push(format!(
                            "{looks} looks at {slot} in {ms} ms, at most {most} are wanted"
                        ));
                    }
                }
            }
            Extra::Slow { calls, ms, most } => {
                let ended = self.world.pass_slow(Duration::from_millis(ms), calls);
                if ended > most {
                    self.world.violations.push(format!(
                        "{ended} calls of {calls:?} in {ms} ms, at most {most} are wanted"
                    ));
                }
            }
            Extra::RestsWithoutFailure => {
                let core = self.world.core.as_ref().unwrap();
                let notices = core.notices();
                let failure = |n: &Notice| {
                    matches!(
                        n.what,
                        What::CannotRead(_) | What::WriteWaits(_) | What::RecordNotSaved(_)
                    )
                };
                if !core.at_rest() || notices.iter().any(failure) {
                    self.world.violations.push(format!(
                        "at rest: {}, the notices are {notices:?}",
                        core.at_rest()
                    ));
                }
            }
            Extra::FailureTold => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices
                    .iter()
                    .any(|n| matches!(n.what, What::CannotRead(_) | What::WriteWaits(_)))
                {
                    self.world
                        .violations
                        .push(format!("a call failed, the notices are {notices:?}"));
                }
            }
            Extra::WordsStand { store, file } => {
                let (held, shown) = (
                    store_words(&self.world.store, &page_id()),
                    words_in(&self.file_text()),
                );
                if !store.iter().all(|w| held.contains(*w))
                    || !file.iter().all(|w| shown.contains(*w))
                {
                    self.world.violations.push(format!("wanted {store:?} in the store and {file:?} in the file, they have {held:?} and {shown:?}"));
                }
            }
            Extra::Watching(watches) => self.world.step(Event::Watching(watches)),
            Extra::ToldDiskRefuses => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices
                    .iter()
                    .any(|n| matches!(n.what, What::Refused(Cause::DiskRefuses(_))))
                {
                    self.world.violations.push(format!(
                        "the disk refused a write, the notices are {notices:?}"
                    ));
                }
            }
            Extra::NoNotice => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices.is_empty() {
                    self.world.violations.push(format!(
                        "nothing is wrong any more, the notices are {notices:?}"
                    ));
                }
            }
            Extra::WaitingSavesFail { ms } => {
                self.world.wait_limit = Some(Duration::from_millis(ms))
            }
            Extra::FeedAgain => self.world.inbox.push(Outside::FeedRestarted),
            Extra::SecondPage => {
                let mut page = Block::new_text(EntityUri::block("p2"), root(), "other");
                page.set_page(true);
                let place = Place {
                    parent: root(),
                    after: Some(page_id()),
                };
                let made = BlockWrite::Create {
                    block: Box::new(StoredBlock { block: page, place }),
                    moved_from: None,
                };
                assert!(matches!(
                    self.world.store.change(&[], &[made]),
                    Applied::Done(_)
                ));
                self.world.take_told();
            }
            Extra::FileText { cut } => {
                let text = "#+ID: p1\n#+TITLE: page\n- w1 <<l1>>\n- w2 <<l2>>\n";
                assert!(
                    self.world.disk.text(FILE).is_none(),
                    "the page has a file already"
                );
                let inode = self.world.disk.create(FILE, text);
                if cut {
                    self.world.disk.cut_next = true;
                    self.world.disk.write_inode(inode, text);
                }
                self.touched();
            }
            Extra::CannotReadTold => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices
                    .iter()
                    .any(|n| matches!(n.what, What::CannotRead(_)))
                {
                    self.world.violations.push(format!(
                        "the folder and the file cannot be read, the notices are {notices:?}"
                    ));
                }
            }
            Extra::SlotsWait { older, newer } => {
                let store = store_words(&self.world.store, &page_id());
                let saved = [older, newer].map(|buffer| {
                    let inode = self.buffers[buffer].as_ref()?.inode;
                    let (name, _) = self.world.disk.names.iter().find(|(_, i)| **i == inode)?;
                    let node = &self.world.disk.inodes[&inode];
                    let new = words_in(&node.text)
                        .iter()
                        .any(|w| self.ledger.words[w].side == Side::Editor && !store.contains(w));
                    (name.starts_with(SLOT_FOLDER) && new).then_some(node.modified_ns)
                });
                let [Some(older), Some(newer)] = saved else {
                    return false;
                };
                if older < newer || self.world.store.damage.is_none() {
                    return false;
                }
                self.world.counts.add(
                    "a new save in the slot that was saved first, beside another new slot text",
                );
            }
            Extra::PageUnreadable => self.world.disk.page_unreadable = true,
            Extra::PageReadable => self.world.disk.page_unreadable = false,
            Extra::HungEnds => self.world.end_hung(),
            Extra::OtherFile { look, page } => {
                assert!(
                    self.world.disk.text(FILE).is_none(),
                    "the page has a file already"
                );
                let text = if page {
                    "#+ID: p2\n#+TITLE: page\n- other\n"
                } else {
                    "a text of another program\n"
                };
                self.world.disk.create(FILE, text);
                self.world.disk.unlisted = Some((FILE, look));
                self.world
                    .counts
                    .add("another file stands at the path of a page without a file");
            }
            Extra::NoPathTold => {
                let core = self.world.core.as_ref().unwrap();
                let notices = core.notices();
                let (_, look) = self.world.disk.unlisted.unwrap();
                // For org a text without an id is a page too.
                let page = is_org() || self.world.disk.text(FILE).unwrap().starts_with("#+ID");
                let told = |n: &Notice| match n.what {
                    What::Refused(Cause::NoPage(_)) => look && !page,
                    What::Refused(Cause::NoPath(_)) => look && page,
                    What::Refused(Cause::DiskRefuses(_)) => !look,
                    _ => false,
                };
                if notices.len() != 1 || !told(&notices[0]) || !core.at_rest() {
                    self.world.violations.push(format!(
                        "a file that no listing shows has the path of the page: one notice and rest wanted, at rest {}, the notices are {notices:?}",
                        core.at_rest()
                    ));
                }
            }
            Extra::FileTextGoes => {
                self.world.disk.unlisted = None;
                self.world
                    .counts
                    .add("a file at the path of a page without a file goes");
                self.world.disk.remove(FILE);
                self.touched();
            }
            Extra::FileAway => {
                let page = page_id();
                let words = store_words(&self.world.store, &page);
                let hidden = hidden_values(&self.world.store, &page);
                let hidden: Vec<_> = (hidden.values())
                    .map(|v| v.as_string().expect("a text"))
                    .collect();
                let gone =
                    super::excused::goes_with_file(words, &self.file_text(), &hidden.join(" "));
                self.ledger.excuse(gone, Why::Removed);
                self.file_went = Some(self.file_text());
                self.typed_file = true;
                self.sides.not_judged = Some(FILE_WENT);
                self.sides.places.not_judged = Some(FILE_WENT);
                self.world.disk.remove(FILE);
                self.touched();
            }
            Extra::FileAgain => {
                assert!(self.world.page_is_deleted(), "the page went with its file");
                let text = self.file_went.take().expect("the file went before");
                self.typed_file = true;
                self.sides.not_judged = Some(FILE_WENT);
                self.sides.places.not_judged = Some(FILE_WENT);
                self.world.disk.create(FILE, &text);
                self.touched();
            }
            Extra::HiddenBack { lines, count, way } => {
                let back = self.world.counts.get(count);
                if back == lines {
                    self.world.counts.add(format!("{way}: {count}"));
                } else {
                    self.world
                        .violations
                        .push(format!("{way}: {back} times, not {lines}: {count}"));
                }
            }
            Extra::FilesOf { page, files } => {
                let disk = &self.world.disk;
                let head = format!("#+ID: {page}\n");
                let of_page = |name: &&String| {
                    !name.starts_with('.')
                        && !name.contains(".kept-")
                        && disk.text(name).unwrap().contains(&head)
                };
                let found: Vec<_> = disk.names.keys().filter(of_page).cloned().collect();
                if found.len() != files {
                    self.world.violations.push(format!(
                        "{files} files of {page} wanted, there are {found:?}"
                    ));
                }
            }
            Extra::CutSlotRow { buffer } => {
                let inode = self.buffers[buffer].as_ref().unwrap().inode;
                let slot = self
                    .world
                    .disk
                    .names
                    .iter()
                    .find(|(_, i)| **i == inode)
                    .unwrap()
                    .0;
                assert!(slot.starts_with(SLOT_FOLDER), "{slot} is no slot");
                self.world
                    .records
                    .cut_slot_rows
                    .insert(SlotName(slot.clone()));
            }
            Extra::BaseTaken(want) => {
                if self.world.first_taken != want {
                    self.world
                        .violations
                        .push(format!("a take-in counts as a base: {}", !want));
                }
            }
            Extra::StoreSaved => {
                let store = &self.world.store;
                if store.saved != store.mem {
                    let (mem, saved) = (&store.mem.version, &store.saved.version);
                    self.world
                        .violations
                        .push(format!("the store has {mem:?}, the saved store {saved:?}"));
                }
            }
            Extra::ToldNotSaved => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices
                    .iter()
                    .any(|n| matches!(n.what, What::RecordNotSaved(_)))
                {
                    self.world.violations.push(format!(
                        "the records are not saved, the notices are {notices:?}"
                    ));
                }
            }
            Extra::OnlyCannotRead => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let vault =
                    |n: &Notice| n.about == About::Vault && matches!(n.what, What::CannotRead(_));
                if !notices.iter().any(vault)
                    || notices.iter().any(|n| n.what == What::VaultNotThere)
                {
                    self.world.violations.push(format!(
                        "the folder is there and cannot be read, the notices are {notices:?}"
                    ));
                }
            }
            Extra::Asks => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let about = About::File(self.world.file.clone());
                if !notices
                    .iter()
                    .any(|n| n.about == about && n.question.is_some())
                {
                    self.world
                        .violations
                        .push(format!("no question about the file stands: {notices:?}"));
                }
            }
            Extra::ToldDamaged => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let block = self.world.store.damage.as_ref().unwrap().block.clone();
                let told = |n: &&Notice| {
                    n.about == About::Line(block.clone())
                        && matches!(&n.what, What::CannotRead(why) if why.0.contains(DAMAGE))
                };
                if notices.iter().filter(told).count() != 1 {
                    self.world.violations.push(format!(
                        "{block:?} cannot be read, the notices are {notices:?}"
                    ));
                }
            }
            Extra::ToldCannotRead => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if !notices
                    .iter()
                    .any(|n| matches!(n.what, What::CannotRead(_)))
                {
                    self.world
                        .violations
                        .push(format!("a read failed again, the notices are {notices:?}"));
                }
            }
            Extra::SlotWordsRead => {
                if self.only_slot.is_empty() || !self.only_slot.is_subset(&self.world.slot_reads) {
                    self.world.violations.push(format!(
                        "the core read {:?} of the words {:?} in a slot",
                        self.world.slot_reads, self.only_slot
                    ));
                }
            }
            Extra::LinesStand => {
                let now = Rows::of_store(&self.world.store, &page_id()).values();
                if let Some((id, was)) = self
                    .remembered
                    .iter()
                    .find(|(id, was)| now.get(id) != Some(was))
                {
                    self.world
                        .violations
                        .push(format!("{id} was {was:?}, now the page has {now:?}"));
                }
            }
            Extra::ShownInPart(want) => {
                let lines = page_lines(&self.world.store, &page_id());
                let values = lines.iter().filter_map(|l| l.block.properties.get(SHOWN));
                let n = values.filter(|v| shown_in_part(v)).count();
                if n != want {
                    self.world
                        .violations
                        .push(format!("{want} lines shown in part wanted, there are {n}"));
                }
            }
            Extra::LateAnswer { pick } => {
                let both = |case: &Self| {
                    let store = store_full(&case.world.store, &page_id());
                    (case.file_text(), store)
                };
                let before = both(self);
                if !self.act(&Action::Answer {
                    at: 0,
                    pick,
                    agent: false,
                    old: true,
                }) {
                    return false;
                }
                if let Err(e) = self.settle() {
                    self.world.violations.push(e);
                }
                let after = both(self);
                let notices = self.world.core.as_ref().unwrap().notices();
                if after != before || notices.iter().all(|n| n.question.is_none()) {
                    self.world.violations.push(format!(
                        "an answer on old versions was carried out\nbefore {before:?}\nafter  {after:?}\nnotices {notices:?}"
                    ));
                }
            }
            Extra::AnswerInVain => {
                let notices = self.world.core.as_ref().unwrap().notices();
                self.answered = notices.into_iter().find_map(|n| n.question);
                self.reads_at_answer = self.world.page_read_texts.len();
                assert!(self.answered.is_some(), "a question stands here");
                let told = self.help();
                if !matches!(&told, Err(e) if e.starts_with("an answer had no effect")) {
                    self.world
                        .violations
                        .push(format!("an answer without an effect gives {told:?}"));
                }
            }
            Extra::CutAsked => {
                let notices = self.world.core.as_ref().unwrap().notices();
                let refused = notices
                    .iter()
                    .filter(|n| matches!(n.what, What::Refused(_)));
                let asked = |n: &&Notice| {
                    matches!(n.what, What::Refused(Cause::CutInLetter)) && n.question.is_some()
                };
                let (refused, asked) = (refused.clone().count(), refused.filter(asked).count());
                if (refused, asked) != (1, 1) || !self.world.disk.is_cut(FILE) {
                    self.world.violations.push(format!(
                        "a page cut in a letter has one question, the notices are {notices:?}"
                    ));
                }
            }
            Extra::NoQuestion => {
                let notices = self.world.core.as_ref().unwrap().notices();
                if let Some(n) = notices.iter().find(|n| n.question.is_some()) {
                    self.world.violations.push(format!(
                        "a question that was answered is asked again: {n:?}"
                    ));
                }
            }
            Extra::RowsFollowed => {
                if self.world.followed != self.world.taken_in {
                    self.world.violations.push(format!(
                        "the rows of the last take-in were not taken: {:?}",
                        self.world.followed
                    ));
                }
            }
        }
        true
    }
}

pub fn holon(op: HolonOp, at: usize) -> Action {
    Action::Holon { op, at, other: 0 }
}

pub fn open(buffer: usize) -> Action {
    Action::Open { buffer }
}

fn broke() -> Action {
    Action::Release {
        at: 0,
        fault: Fault::Before,
    }
}

/// The page shows w5, which buffer 0 never read, buffer 2 read it, and a write
/// of another line stops at `stop` with the page off its path.
fn page_off(stop: Action, then: Vec<Action>) -> Vec<Action> {
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let steps = vec![
        open(0),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        open(1),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        Action::Rest,
        open(2),
        damage(),
        typed(0, TextOp::Edit, 1),
        late(0),
        Action::Extra(Extra::Pass { ms: 2000 }),
        typed(1, TextOp::Edit, 1),
        late(1),
        Action::Extra(Extra::Pass { ms: 0 }),
        typed(0, TextOp::Edit, 1),
        late(0),
        Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
        damage(),
        Action::Extra(Extra::NoSwap),
        Action::ReleaseKind {
            kind: Kind::Change,
            fault: Fault::Hang,
        },
        stop,
        holon(HolonOp::EditBold, 7),
    ];
    after(steps, then)
}

pub fn typed(buffer: usize, op: TextOp, at: usize) -> Action {
    Action::Type {
        buffer,
        op,
        at,
        other: 0,
    }
}

pub fn save(buffer: usize) -> Action {
    Action::Save {
        buffer,
        how: SaveHow::InPlace,
    }
}

pub fn late(buffer: usize) -> Action {
    Action::Late { buffer }
}

pub fn release(kind: Kind) -> Action {
    Action::ReleaseKind {
        kind,
        fault: Fault::None,
    }
}

fn within(ms: i64, step: Action) -> Action {
    Action::Extra(Extra::Within {
        ms,
        step: Box::new(step),
    })
}

const CRASH: Action = Action::Crash { back: 0 };

/// A slot is looked at 1 s, 5 min and 10 min after its last change.
const TO_THE_LOOK: Action = Action::Advance { ms: 300_100 };

pub type Example = (&'static str, Start, Vec<Action>, Want);

pub fn both(name: &'static str, steps: Vec<Action>) -> Example {
    (name, Start::Both, steps, Want::Nothing)
}

/// After these steps buffer 0 holds a slot open, with the page as it was at
/// the start, and the core is at rest.
fn slot_open() -> Vec<Action> {
    vec![open(0), holon(HolonOp::Edit, 0), Action::Rest]
}

/// Two programs hold one slot; the kept copy of the first text ends with
/// `fault`, then the second one saves its older text over it.
fn keep_then_saved(fault: Fault) -> Vec<Action> {
    vec![
        open(1),
        open(0),
        holon(HolonOp::Edit, 0),
        Action::Rest,
        typed(0, TextOp::Garble, 0),
        late(0),
        Action::Advance { ms: 600_100 },
        Action::RunUntil(Kind::Keep),
        Action::ReleaseKind {
            kind: Kind::Keep,
            fault,
        },
        late(1),
        Action::Rest,
    ]
}

/// `times` writes that end in the middle of a letter, over a word at the end of
/// a text that is no outline; then Holon writes its page again.
fn cut_writes(times: usize) -> Vec<Action> {
    let mut steps = vec![
        Action::Extra(Extra::OnlyOutline),
        open(0),
        typed(0, TextOp::Garble, 0),
        save(0),
        Action::Settle,
    ];
    for _ in 0..times {
        steps.extend([Action::CutSlots, open(1), save(1)]);
    }
    steps.extend([
        Action::Settle,
        Action::Answer {
            at: 0,
            pick: 0,
            agent: false,
            old: false,
        },
        Action::Rest,
    ]);
    steps
}

pub fn after(mut first: Vec<Action>, then: Vec<Action>) -> Vec<Action> {
    first.extend(then);
    first
}

/// Program 0 opens the page before its third line has an id, and saves this
/// line late two times. Program 1 saves the same line late with its id.
fn late_saves_of_two_programs() -> Vec<Action> {
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    vec![
        Action::AtOnce,
        open(0),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        open(1),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        Action::Rest,
        damage(),
        typed(0, TextOp::Edit, 2),
        late(0),
        Action::Extra(Extra::Pass { ms: 2_000 }),
        typed(1, TextOp::Edit, 2),
        late(1),
        Action::Extra(Extra::Pass { ms: 0 }),
        typed(0, TextOp::Edit, 2),
        late(0),
        Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
        damage(),
        open(2),
    ]
}

/// Buffers 0 and 1 hold a slot each, both came off in the same second.
fn two_slots() -> Vec<Action> {
    vec![
        open(0),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        open(1),
        holon(HolonOp::Edit, 0),
        Action::Settle,
    ]
}

/// Holon makes a line with the same text beside a line that the file had
/// without an id, and the old buffer then edits its own line in the slot.
fn same_text_of_holon() -> Vec<Example> {
    let text = |lines| Action::Extra(Extra::Text { buffer: 0, lines });
    let mut cases = Vec::new();
    for above in [true, false] {
        for (what, first, then, hidden, lines) in [
            ("alone", "- A\n", "- B\n", false, 2),
            ("with a child", "- A\n  - C\n", "- B\n  - C\n", false, 3),
            ("with a hidden value", "- A\n", "- B\n", true, 2),
        ] {
            let mut steps = vec![open(0), text(first), save(0), Action::Settle];
            steps.extend(hidden.then(|| holon(HolonOp::SetHidden, 0)));
            steps.extend([
                Action::Extra(Extra::RememberLines),
                Action::Extra(Extra::HolonSame { at: 0, above }),
                Action::Settle,
                text(then),
                late(0),
                Action::Rest,
                Action::Extra(Extra::TextIs { from: "A", to: "B" }),
                Action::Extra(Extra::Lines(lines)),
            ]);
            let side = if above { "above" } else { "below" };
            let name = format!(
                "Holon makes a line with the same text {side} a line without an id, {what}, and the old buffer edits it"
            );
            cases.push(both(Box::leak(name.into_boxed_str()), steps));
        }
    }
    cases
}

/// Two sections without ids with equal lines, and the user moves one above the
/// other: each line stays below its own section.
fn moved_sections() -> Vec<Example> {
    let text = |lines| Action::Extra(Extra::Text { buffer: 0, lines });
    let mut cases = Vec::new();
    for (into, last) in [("the page", save(0)), ("the slot", late(0))] {
        for (what, edit) in [
            ("alone", None),
            ("while Holon edits one of the equal lines", Some(1)),
        ] {
            let mut steps = vec![
                open(0),
                text("- X\n  - A\n- Y\n  - A\n"),
                save(0),
                Action::Settle,
                Action::Extra(Extra::RememberLines),
            ];
            steps.extend(edit.map(|at| holon(HolonOp::Edit, at)));
            steps.extend([
                text("- Y\n  - A\n- X\n  - A\n"),
                last.clone(),
                Action::Rest,
                Action::Extra(Extra::ParentsStand),
                Action::Extra(Extra::Lines(4)),
            ]);
            let name = format!(
                "a section without ids moves above another one with an equal line, in {into}, {what}"
            );
            cases.push(both(Box::leak(name.into_boxed_str()), steps));
        }
    }
    cases
}

/// Two equal lines without ids, then a text from before the ids with a line
/// above them.
fn equal_lines() -> Vec<Example> {
    let text = |lines| Action::Extra(Extra::Text { buffer: 0, lines });
    let equal = || vec![open(0), text("- A :p=1:\n- A :p=2:\n"), save(0)];
    let first = [
        (
            "before the slot is free",
            vec![Action::RunUntil(Kind::FreeSlot)],
            save(0),
        ),
        (
            "while the write is open",
            vec![Action::RunUntil(Kind::Change)],
            save(0),
        ),
        ("into the slot", vec![Action::Settle], late(0)),
    ];
    let mut cases = Vec::new();
    for (when, to_there, put) in first {
        for edit in [false, true] {
            let mut steps = after(equal(), to_there.clone());
            steps.extend(edit.then(|| holon(HolonOp::Edit, 1)));
            steps.extend([
                Action::Extra(Extra::RememberLines),
                text("- X\n- A :p=1:\n- A :p=2:\n"),
                put.clone(),
                Action::Rest,
                Action::Extra(Extra::LinesStand),
                Action::Extra(Extra::Lines(3)),
            ]);
            let edited = if edit {
                ", Holon edits the second one"
            } else {
                ""
            };
            let name = format!("equal lines without ids and a new line above them, {when}{edited}");
            cases.push(both(Box::leak(name.into_boxed_str()), steps));
        }
    }
    cases
}

/// A program writes into a slot while its removal runs.
fn saves_into_a_slot_that_goes() -> Vec<Example> {
    let gap = |then: Vec<Action>| {
        let first = vec![
            Action::Advance { ms: 600_100 },
            Action::Extra(Extra::SlotAside { buffer: 0 }),
            typed(0, TextOp::Edit, 1),
            late(0),
        ];
        after(slot_open(), after(first, then))
    };
    let lost = Action::ReleaseKind {
        kind: Kind::RemoveSlot,
        fault: Fault::Before,
    };
    let at_removal = |same_stamp| {
        let then = vec![
            Action::Advance { ms: 600_100 },
            typed(0, TextOp::Edit, 1),
            Action::Extra(Extra::SaveAtRemoval {
                buffer: 0,
                same_stamp,
            }),
            Action::Rest,
            Action::Extra(Extra::WordKept("w5")),
        ];
        after(slot_open(), then)
    };
    vec![
        both(
            "a save into a slot in the second of its removal",
            at_removal(false),
        ),
        both(
            "a save into a slot in the second of its removal, with the same stamp",
            at_removal(true),
        ),
        both(
            "a save into a slot while its removal runs",
            gap(vec![release(Kind::RemoveSlot), Action::Rest]),
        ),
        both(
            "a save into a slot while its removal runs, a look falls due before its end",
            gap(vec![
                Action::Advance { ms: 300_100 },
                release(Kind::RemoveSlot),
                Action::Rest,
            ]),
        ),
        // The next try after 5 s puts the text back, so no rest shows the
        // notice.
        both(
            "a save into a slot while its removal runs, and the text cannot be put back",
            gap(vec![
                Action::Extra(Extra::RememberLines),
                lost,
                Action::Extra(Extra::SlotTextTold),
                Action::Rest,
                Action::Extra(Extra::TextIs {
                    from: "w2",
                    to: "w5",
                }),
            ]),
        ),
        both(
            "a save into a slot while its removal runs, then a stop before its end",
            gap(vec![Action::Crash { back: 0 }, Action::Rest]),
        ),
        both(
            "a stop inside the removal of a slot",
            after(
                slot_open(),
                vec![
                    Action::Advance { ms: 600_100 },
                    Action::Extra(Extra::SlotAside { buffer: 0 }),
                    Action::Crash { back: 0 },
                    Action::Rest,
                ],
            ),
        ),
    ]
}

/// Holon decided to take a line away, the file lost it by itself, and Holon
/// brings it back: the line stands in both orders.
fn one_line_deleted_on_both_sides() -> Vec<Example> {
    let gone = [typed(0, TextOp::Delete, 1), save(0)];
    let into_slot = [
        Action::RunUntil(Kind::SaveRecords),
        typed(0, TextOp::Delete, 1),
        late(0),
    ];
    let back = holon(HolonOp::BringBack, 0);
    let mut cases = Vec::new();
    for (into, person) in [("the page", &gone[..]), ("the slot", &into_slot[..])] {
        for back_first in [false, true] {
            let mut steps = vec![
                Action::Rest,
                Action::Extra(Extra::RememberLines),
                open(0),
                holon(HolonOp::Delete, 1),
                Action::RunUntil(Kind::Change),
            ];
            steps.extend(back_first.then(|| back.clone()));
            steps.extend_from_slice(person);
            steps.extend((!back_first).then(|| back.clone()));
            steps.extend([
                Action::Rest,
                Action::Extra(Extra::LinesStand),
                Action::Extra(Extra::Lines(3)),
            ]);
            let order = if back_first { "before" } else { "after" };
            let name = format!(
                "a line deleted on both sides, Holon brings it back {order} the person saves into {into}"
            );
            cases.push(both(Box::leak(name.into_boxed_str()), steps));
        }
    }
    cases.push(both(
        "a line that Holon brought back at rest, then the person deletes it",
        vec![
            Action::Rest,
            holon(HolonOp::Delete, 1),
            Action::Rest,
            back,
            Action::Rest,
            Action::Extra(Extra::RememberLines),
            open(0),
            typed(0, TextOp::Delete, 1),
            save(0),
            Action::Rest,
            Action::Extra(Extra::LineGone("w2")),
            Action::Extra(Extra::LinesStand),
            Action::Extra(Extra::Lines(2)),
        ],
    ));
    cases.push(both(
        "an edit is taken back while its take-in runs, then a stop before the record (und1b12)",
        vec![
            Action::Rest,
            open(0),
            typed(0, TextOp::Edit, 1),
            save(0),
            Action::RunUntil(Kind::Apply),
            Action::Undo { buffer: 0 },
            save(0),
            release(Kind::Apply),
            Action::RunUntil(Kind::SaveRecords),
            Action::Crash { back: 0 },
            Action::Rest,
            Action::Extra(Extra::WordKept("w2")),
        ],
    ));
    cases
}

/// More lines with one written id, then a text with one more or one less
/// between them: the others keep their ids.
fn one_id_two_times() -> Vec<Example> {
    let text = |lines| Action::Extra(Extra::Text { buffer: 0, lines });
    let mut cases = Vec::new();
    for (when, to_there) in [
        ("at rest", Action::Settle),
        ("while the write is open", Action::RunUntil(Kind::Change)),
    ] {
        // The text goes into the slot, and a line that a slot lacks is not
        // deleted.
        let into_slot = matches!(to_there, Action::RunUntil(_));
        for (what, first, then, gone, lines, stays) in [
            (
                "a line pasted between two lines with one id",
                "- A <<l1>>\n- B <<l1>>\n",
                "- A <<l1>>\n- N <<l1>>\n- B <<l1>>\n",
                None,
                3,
                1,
            ),
            (
                "the middle one of three lines with one id deleted",
                "- A <<l1>>\n- B <<l1>>\n- C <<l1>>\n",
                "- A <<l1>>\n- C <<l1>>\n",
                Some("B"),
                2,
                2,
            ),
        ] {
            for edit in [false, true] {
                let mut steps = vec![open(0), text(first), save(0), to_there.clone()];
                steps.extend(edit.then(|| holon(HolonOp::Edit, stays)));
                steps.extend([Action::Extra(Extra::RememberLines), text(then), save(0)]);
                steps.extend(
                    (into_slot && gone.is_some()).then_some(Action::Extra(Extra::StoreLinesStay)),
                );
                steps.push(Action::Rest);
                let gone = gone.filter(|_| !into_slot);
                let lines = if into_slot { 3 } else { lines };
                steps.extend(gone.map(|text| Action::Extra(Extra::LineGone(text))));
                steps.extend([
                    Action::Extra(Extra::LinesStand),
                    Action::Extra(Extra::Lines(lines)),
                ]);
                let edited = if edit {
                    ", Holon edits the one that stays"
                } else {
                    ""
                };
                let name = format!("{what}, {when}{edited}");
                cases.push(both(Box::leak(name.into_boxed_str()), steps));
            }
        }
    }
    cases
}

/// Runs the calls until none is open; a half save stays half.
const NO_LIST: Action = Action::ReleaseKind {
    kind: Kind::List,
    fault: Fault::Before,
};

/// The first choice of the first question.
const FIRST_ANSWER: Action = Action::Answer {
    at: 0,
    pick: 0,
    agent: false,
    old: false,
};

/// A late save goes into the slot, `cause` holds its take-in back, and the
/// notice stands until the rest.
fn slot_text_held(cause: Vec<Action>) -> Vec<Action> {
    let mut steps = slot_open();
    steps.extend([typed(0, TextOp::Edit, 1), late(0)]);
    steps.extend(cause);
    steps.extend([Action::Extra(Extra::SlotIsTold), Action::Rest]);
    steps
}

/// A save of line 2 lands late in a slot, and nobody can read the slot. A write
/// of Holon changes the line, then the program saves the page over it: with the
/// text from before its late save, or (`new_word`) with another one. The stop
/// comes before the core reads this page.
fn slot_text_and_a_stop(damage: Option<Action>, new_word: bool) -> Vec<Action> {
    use Action::*;
    let kind = |kind, fault| ReleaseKind { kind, fault };
    let mut steps = vec![
        open(0),
        holon(HolonOp::Edit, 0),
        Rest,
        typed(0, TextOp::Edit, 1),
        late(0),
        Advance { ms: 600_100 },
        kind(Kind::ReadSlot, Fault::Before),
        holon(HolonOp::AddChild, 3),
        if new_word {
            typed(0, TextOp::Edit, 1)
        } else {
            Undo { buffer: 0 }
        },
        holon(HolonOp::Edit, 2),
        kind(Kind::Change, Fault::None),
    ];
    steps.extend(damage);
    steps.extend([
        Save {
            buffer: 0,
            how: SaveHow::DeleteCreate,
        },
        Stop,
        kind(Kind::LookAtSlot, Fault::Before),
        Rest,
    ]);
    steps
}

const NO_LIST_YET: Action = Action::RunUntil(Kind::List);

/// A write landed just before the end of the process, and its record is still
/// open. After the start Holon deletes the line that this write brought (all4).
fn deleted_after_a_start() -> Vec<Example> {
    let gone = |left| {
        vec![
            holon(HolonOp::Delete, 2),
            Action::Rest,
            Action::Extra(Extra::Lines(left)),
        ]
    };
    let first = |hang: bool, title: bool| {
        let mut steps = vec![
            holon(HolonOp::Delete, 2),
            Action::Settle,
            holon(HolonOp::AddAfter, 1),
            Action::Deliver {
                at: 0,
                double: false,
            },
            Action::Release {
                at: 0,
                fault: Fault::None,
            },
            CRASH,
        ];
        steps.extend(title.then(|| holon(HolonOp::Title, 0)));
        if hang {
            steps.push(Action::Release {
                at: 0,
                fault: Fault::None,
            });
            steps.push(Action::Release {
                at: 3,
                fault: Fault::Hang,
            });
        }
        steps.push(Action::Stop);
        after(steps, gone(2))
    };
    let case = |name, steps| (name, Start::FileOnly, steps, Want::Nothing);
    vec![
        case(
            "a save hangs, a stop writes a new line, then Holon deletes it (all4)",
            first(true, true),
        ),
        case(
            "a stop writes a new line and a new title, then Holon deletes the line",
            first(false, true),
        ),
        case(
            "a stop writes a new line, then Holon deletes it",
            first(false, false),
        ),
        both(
            "a new line is written, the process ends before the record of it, then Holon deletes the line",
            after(
                vec![
                    Action::Rest,
                    holon(HolonOp::AddAfter, 1),
                    Action::RunUntil(Kind::Change),
                    release(Kind::Change),
                    CRASH,
                ],
                gone(3),
            ),
        ),
    ]
}

/// The lines that a stop or a slot without its old text must not take away or
/// move.
fn stopped_writes_and_broken_slots() -> Vec<Example> {
    let text = |buffer, lines| Action::Extra(Extra::Text { buffer, lines });
    let remember = || Action::Extra(Extra::RememberLines);
    let stands = |lines| {
        [
            Extra::LinesStand,
            Extra::ParentsStand,
            Extra::OrderStands,
            Extra::Lines(lines),
        ]
        .map(Action::Extra)
    };
    let mut cases = Vec::new();

    // Known limit: the last line comes back.
    let mut last = vec![
        Action::Rest,
        Action::Holon {
            op: HolonOp::Move,
            at: 2,
            other: 1,
        },
        remember(),
        Action::RunUntil(Kind::Change),
        Action::RunUntil(Kind::SaveRecords),
        CRASH,
        open(0),
        typed(0, TextOp::Delete, 2),
        save(0),
        Action::Extra(Extra::StoreLinesStay),
        Action::Rest,
    ];
    last.extend(stands(3));
    cases.push(both(
        "the last line cut after a stop beside a move in Holon comes back",
        last,
    ));

    let step = || Action::Release {
        at: 0,
        fault: Fault::None,
    };
    for (name, op, at) in [
        // Only without an exchange of names is the text half: there the new
        // line stands at the end, else it would be the parent of the next line.
        (
            "a write stops between two lines, the user adds a line to the half text",
            TextOp::Add,
            1,
        ),
        (
            "a write stops between two lines, the user adds a line below the last one of the half text",
            TextOp::AddChild,
            0,
        ),
    ] {
        let mut half = Vec::from_iter((op == TextOp::Add).then_some(Action::Extra(Extra::NoSwap)));
        half.extend([
            Action::Rest,
            Action::Extra(Extra::PartEnds {
                line: 2,
                behind: ">>",
            }),
            holon(HolonOp::Edit, 0),
            remember(),
            Action::RunUntil(Kind::Change),
            step(),
            step(),
            CRASH,
            open(0),
            typed(0, op, at),
            save(0),
            Action::Rest,
            Action::Extra(Extra::LinesStand),
        ]);
        half.push(Action::Extra(Extra::ParentsStand));
        half.push(Action::Extra(Extra::Lines(4)));
        cases.push((name, Start::Both, half, Want::Nothing));
    }

    // The first part of a save over a line that the open write moved to the
    // top.
    cases.push(both(
        "Holon moves the last line to the top, a stop after the exchange, an old buffer is saved in part",
        vec![
            Action::Rest,
            open(0),
            Action::Holon { op: HolonOp::Move, at: 2, other: 2 },
            Action::RunUntil(Kind::Change),
            Action::RunUntil(Kind::SaveRecords),
            CRASH,
            text(0, "- E <<l1>>\n  - w2 <<l2>>\n"),
            save(0),
            Action::Extra(Extra::StoreLinesStay),
            Action::Rest,
            Action::Extra(Extra::Lines(3)),
        ],
    ));
    let section = "- m <<l1>>\n  - c1 <<l2>>\n  - c2 <<l3>>\n- o <<l4>>\n";
    cases.push(both(
        "Holon edits a line, a stop with the open write, the user moves a line out of its section and saves in part",
        vec![
            open(0),
            text(0, section),
            save(0),
            Action::Rest,
            open(0),
            holon(HolonOp::Edit, 3),
            Action::RunUntil(Kind::Change),
            CRASH,
            text(0, "- c1 <<l2>>\n"),
            save(0),
            Action::Extra(Extra::StoreLinesStay),
            Action::Rest,
            Action::Extra(Extra::Lines(4)),
        ],
    ));
    cases.push(both(
        "Holon edits a line, a stop with the open write, the user deletes another line and saves the whole page",
        vec![
            Action::Rest,
            remember(),
            open(0),
            holon(HolonOp::Edit, 0),
            Action::RunUntil(Kind::Change),
            CRASH,
            typed(0, TextOp::Delete, 1),
            save(0),
            Action::Rest,
            Action::Extra(Extra::LineGone("w2")),
            Action::Extra(Extra::Lines(2)),
        ],
    ));

    for landed in [false, true] {
        let mut steps = vec![
            Action::Rest,
            remember(),
            holon(HolonOp::Delete, 1),
            Action::RunUntil(Kind::Change),
        ];
        steps.extend(landed.then_some(Action::RunUntil(Kind::SaveRecords)));
        steps.push(CRASH);
        if !landed {
            steps.extend([open(0), typed(0, TextOp::Delete, 1), save(0)]);
        }
        steps.extend([holon(HolonOp::BringBack, 0), Action::Rest]);
        steps.extend(stands(3));
        let name = match landed {
            true => "Holon deletes a line, a stop after the exchange, Holon brings the line back",
            false => {
                "Holon deletes a line, a stop before the exchange, the user deletes it too, Holon brings it back"
            }
        };
        cases.push(both(name, steps));
    }

    // The file that comes off has a text that is no outline.
    let broken = || {
        vec![
            Action::Rest,
            open(0),
            open(2),
            typed(2, TextOp::Garble, 0),
            save(2),
            Action::Rest,
            remember(),
        ]
    };
    let copy = Want::Stays("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. }));
    for (name, moved) in [
        (
            "a slot without a readable old text has a line below another one and a new line",
            vec![
                Action::Type {
                    buffer: 0,
                    op: TextOp::MoveUnder,
                    at: 2,
                    other: 0,
                },
                typed(0, TextOp::Add, 0),
            ],
        ),
        (
            "a slot without a readable old text has two lines in another order and a new line",
            vec![text(0, "- w2 <<l2>>\n- w1 <<l1>>\n- N\n")],
        ),
    ] {
        let mut steps = after(broken(), moved);
        steps.extend([late(0), Action::Rest]);
        steps.extend(stands(4));
        cases.push((name, Start::Both, steps, copy));
    }
    let mut remade = broken();
    remade.extend([
        holon(HolonOp::Delete, 1),
        Action::Rest,
        typed(0, TextOp::Add, 0),
        late(0),
        Action::Rest,
    ]);
    remade.extend([Extra::LinesStand, Extra::Lines(4)].map(Action::Extra));
    cases.push((
        "a slot without a readable old text has a line that Holon deleted",
        Start::Both,
        remade,
        // The row of the deletion proves that the line was there before.
        Want::Has("Life about the line", |n| {
            n.what == What::Overruled(Overruled::Life)
                && n.about == About::Line(EntityUri::block("l2"))
        }),
    ));
    let mut noted = vec![
        Action::Rest,
        open(1),
        typed(1, TextOp::Delete, 1),
        holon(HolonOp::Edit, 1),
        save(1),
    ];
    noted.extend(broken());
    noted.extend([typed(0, TextOp::Add, 0), late(0), Action::Rest]);
    noted.extend(stands(4));
    cases.push((
        "a slot without a readable old text beside a line that was put back",
        Start::Both,
        noted,
        Want::Stays("PutBack", |n| n.what == What::PutBack),
    ));

    let section = "- S <<l1>>\n  - c <<l2>>\n";
    for (part, copied) in [
        (
            "section line",
            "- SX <<l1>>\n  - c <<l2>>\n- S <<l1>>\n  - c <<l2>>\n",
        ),
        (
            "line below it",
            "- S <<l1>>\n  - cX <<l2>>\n- S <<l1>>\n  - c <<l2>>\n",
        ),
    ] {
        for slot in [false, true] {
            let mut steps = vec![
                open(0),
                text(0, section),
                save(0),
                Action::Rest,
                open(0),
                holon(HolonOp::Edit, 1),
            ];
            steps.extend(slot.then_some(Action::Settle));
            steps.extend([
                remember(),
                text(0, copied),
                if slot { late(0) } else { save(0) },
                Action::Rest,
            ]);
            steps.extend(stands(4));
            let into = if slot { "a slot" } else { "the page" };
            let name = format!(
                "a section pasted above itself, the {part} of the copy changed, into {into}"
            );
            cases.push(both(Box::leak(name.into_boxed_str()), steps));
        }
    }
    cases
}

/// A value that the file shows in part or not at all.
fn shown_in_part_cases() -> Vec<Example> {
    let copy = |n: &holon_file_sync::notice::Notice| matches!(n.what, What::KeptCopy { .. });
    let steps = |set, op, left| {
        let only = if set == HolonOp::SetPart {
            Extra::OnlyOutline
        } else {
            Extra::ShownInPart(0)
        };
        vec![
            Action::Extra(only),
            holon(set, 0),
            Action::Rest,
            Action::Extra(Extra::ShownInPart(1)),
            open(0),
            typed(0, op, 0),
            save(0),
            Action::Rest,
            Action::Extra(Extra::ShownInPart(left)),
        ]
    };
    let (has, lacks) = (Want::Has("KeptCopy", copy), Want::Lacks("KeptCopy", copy));
    let (part, unseen) = (HolonOp::SetPart, HolonOp::SetUnseen);
    vec![
        (
            "the user replaces a value that the file shows in part",
            Start::Both,
            steps(part, TextOp::SetShown, 0),
            has,
        ),
        (
            "the user sets a value that the file does not show",
            Start::Both,
            steps(unseen, TextOp::SetShown, 0),
            has,
        ),
        (
            "the user edits the text of a line with a value shown in part",
            Start::Both,
            steps(part, TextOp::Edit, 1),
            lacks,
        ),
        (
            "the user edits the text of a line with a value not shown",
            Start::Both,
            steps(unseen, TextOp::Edit, 1),
            lacks,
        ),
    ]
}

/// A stop after the save of an open write and before the exchange, the user
/// edits another line, and the first look at the slot fails or hangs.
fn notes_that_the_user_closes() -> Vec<Example> {
    let reads = |what| Action::Extra(Extra::Reads(what));
    let closes = || Action::Extra(Extra::ClosesRead);
    let put_back = || {
        vec![
            Action::Rest,
            open(1),
            typed(1, TextOp::Delete, 1),
            holon(HolonOp::Edit, 1),
            save(1),
            Action::Rest,
            reads(What::PutBack),
        ]
    };
    let mut cases = vec![
        (
            "the user closes the note of a line that was put back",
            Start::Both,
            after(put_back(), vec![closes(), Action::Rest]),
            Want::Ends("PutBack", |n| n.what == What::PutBack),
        ),
        both(
            "the user closes the notice of a damaged page",
            vec![
                Action::DamagePage {
                    at: 0,
                    lines_gone: false,
                },
                Action::Extra(Extra::Pass { ms: 10_000 }),
                Action::Close { at: 0 },
                Action::Extra(Extra::ToldDamaged),
                Action::Rest,
            ],
        ),
    ];
    let moved = [
        Action::Type {
            buffer: 0,
            op: TextOp::MoveUnder,
            at: 1,
            other: 1,
        },
        Action::Holon {
            op: HolonOp::Move,
            at: 1,
            other: 1,
        },
    ];
    let deleted = [typed(0, TextOp::Edit, 1), holon(HolonOp::Delete, 1)];
    let place: fn(&Notice) -> bool = |n| n.what == What::Overruled(Overruled::Place);
    let life: fn(&Notice) -> bool = |n| n.what == What::Overruled(Overruled::Life);
    for (stale, ended, sides, over, name, is) in [
        (
            "the user closes PutBack after the line got Overruled(Place)",
            "the user closes Overruled(Place)",
            moved,
            Overruled::Place,
            "Overruled(Place)",
            place,
        ),
        (
            "the user closes PutBack after the line got Overruled(Life)",
            "the user closes Overruled(Life)",
            deleted,
            Overruled::Life,
            "Overruled(Life)",
            life,
        ),
    ] {
        let mut steps = after(put_back(), vec![open(0)]);
        steps.extend(sides);
        steps.extend([save(0), Action::Rest, closes(), Action::Rest]);
        cases.push((stale, Start::Both, steps.clone(), Want::Stays(name, is)));
        steps.extend([reads(What::Overruled(over)), closes(), Action::Rest]);
        cases.push((ended, Start::Both, steps, Want::Ends(name, is)));
    }
    cases
}

/// A person deletes a slot while the save after its take-in runs, and a look
/// finds it empty before that save ends.
fn a_slot_goes_beside_the_save_of_its_row() -> Vec<Example> {
    let first = vec![
        typed(0, TextOp::Edit, 1),
        late(0),
        TO_THE_LOOK,
        release(Kind::Apply),
        Action::RunUntil(Kind::SaveRecords),
    ];
    let alone = Action::Extra(Extra::SlotLeftAlone { ms: 1_300_000 });
    // The count of the looks starts at the end of the save, so a look that
    // follows at once is one too many.
    let then = vec![
        Action::Extra(Extra::DeleteSlot { buffer: 0 }),
        TO_THE_LOOK,
        release(Kind::LookAtSlot),
        release(Kind::SaveRecords),
        alone.clone(),
        CRASH,
        alone,
        Action::Rest,
    ];
    vec![both(
        "a person deletes a slot while the save after its take-in runs, then a start",
        after(slot_open(), after(first, then)),
    )]
}

/// The next good listing brings what a refusal, a lost event or a lost watcher
/// left behind, and a restart of the feed asks for a save of the store.
fn listings_that_repair() -> Vec<Example> {
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let quiet = |ms| Action::Extra(Extra::JobsWithin { ms, most: 0 });
    let stand = |store, file| Action::Extra(Extra::WordsStand { store, file });
    let refused_at = |kind| {
        [
            Action::RunUntil(kind),
            Action::ReleaseKind {
                kind,
                fault: Fault::Never,
            },
        ]
    };
    let refused = || refused_at(Kind::Change);
    // Nothing but the next good listing gives one more try.
    let tried_again = |mut first: Vec<Action>, file| {
        first.extend([
            pass(1_000),
            Action::Extra(Extra::ToldDiskRefuses),
            quiet(230_000),
            pass(80_000),
        ]);
        first.extend([
            stand(file, file),
            Action::Extra(Extra::NoNotice),
            Action::Rest,
        ]);
        first
    };
    let edit_refused = || {
        after(
            vec![Action::Rest, holon(HolonOp::Edit, 0)],
            refused().to_vec(),
        )
    };
    let lost = || {
        vec![
            open(0),
            typed(0, TextOp::Edit, 0),
            save(0),
            Action::Lose { at: 0 },
        ]
    };
    // The second edit comes without its event while a write is open.
    let restarted = || {
        vec![
            Action::Rest,
            holon(HolonOp::Edit, 0),
            Action::RunUntil(Kind::View),
            holon(HolonOp::Edit, 1),
            Action::Lose { at: 0 },
            Action::Deliver {
                at: 0,
                double: false,
            },
            Action::RunUntil(Kind::Change),
            release(Kind::Change),
        ]
    };
    let hidden_told_by_the_feed = || {
        vec![
            Action::Rest,
            holon(HolonOp::SetHidden, 0),
            Action::Lose { at: 0 },
        ]
    };
    let record = || {
        vec![
            Action::RunUntil(Kind::SaveRecords),
            release(Kind::SaveRecords),
        ]
    };
    vec![
        both(
            "the disk refuses a write, the next listing gives one more try",
            tried_again(edit_refused(), &["w4"]),
        ),
        both(
            "the disk refuses a write two times, each listing gives one more try",
            tried_again(
                after(
                    after(
                        edit_refused(),
                        vec![pass(1_000), Action::Advance { ms: 302_000 }],
                    ),
                    refused().to_vec(),
                ),
                &["w4"],
            ),
        ),
        both(
            "the disk refuses a write shortly before a listing, only the listing after it gives one more try",
            after(
                after(
                    vec![
                        Action::Rest,
                        Action::Advance { ms: 272_000 },
                        holon(HolonOp::Edit, 0),
                    ],
                    refused().to_vec(),
                ),
                vec![
                    pass(1_000),
                    quiet(200_000),
                    Action::Extra(Extra::ToldDiskRefuses),
                    pass(140_000),
                    stand(&["w4"], &["w4"]),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the disk refuses a free slot, the next listing gives one more try",
            tried_again(
                after(
                    vec![Action::Rest, holon(HolonOp::Edit, 0)],
                    refused_at(Kind::FreeSlot).to_vec(),
                ),
                &["w4"],
            ),
        ),
        (
            "the disk refuses a free slot for the first write of a page",
            Start::PageOnly,
            tried_again(
                after(vec![Action::AtOnce], refused_at(Kind::FreeSlot).to_vec()),
                &["w1", "w2"],
            ),
            Want::Nothing,
        ),
        (
            "the disk refuses a free slot for the first write of a page, and Holon edits the page",
            Start::PageOnly,
            after(
                after(vec![Action::AtOnce], refused_at(Kind::FreeSlot).to_vec()),
                vec![
                    pass(1_000),
                    Action::Extra(Extra::ToldDiskRefuses),
                    holon(HolonOp::Edit, 0),
                    pass(310_000),
                    stand(&["w4"], &["w4"]),
                    Action::Rest,
                ],
            ),
            Want::Nothing,
        ),
        (
            "the disk refuses a free slot for the first write of a page, then the process ends",
            Start::PageOnly,
            after(
                after(vec![Action::AtOnce], refused_at(Kind::FreeSlot).to_vec()),
                vec![
                    pass(1_000),
                    CRASH,
                    pass(310_000),
                    stand(&["w1", "w2"], &["w1", "w2"]),
                    Action::Rest,
                ],
            ),
            Want::Nothing,
        ),
        (
            "the disk refuses the first write of a page, the next listing gives one more try",
            Start::PageOnly,
            tried_again(
                after(vec![Action::AtOnce], refused().to_vec()),
                &["w1", "w2"],
            ),
            Want::Nothing,
        ),
        (
            "the disk refuses the first write of a page, and Holon edits it while the save of the refusal takes 5 s",
            Start::PageOnly,
            after(
                after(vec![Action::AtOnce], refused().to_vec()),
                vec![
                    holon(HolonOp::Edit, 0),
                    // No second first write before the refusal is in the
                    // records.
                    Action::Extra(Extra::Slow {
                        calls: &[
                            (Kind::SaveRecords, 5_000),
                            (Kind::View, 1),
                            (Kind::Change, 1),
                        ],
                        ms: 4_000,
                        most: 0,
                    }),
                    Action::Extra(Extra::Slow {
                        calls: &[(Kind::SaveRecords, 5_000)],
                        ms: 60_000,
                        most: usize::MAX,
                    }),
                    stand(&["w4"], &["w4"]),
                    Action::Extra(Extra::FilesOf {
                        page: "p1",
                        files: 1,
                    }),
                    Action::Extra(Extra::NoNotice),
                    Action::Rest,
                ],
            ),
            Want::Nothing,
        ),
        both(
            "the watcher goes, and the event of a save is lost",
            after(
                after(
                    vec![Action::Rest, Action::Extra(Extra::Watching(false))],
                    lost(),
                ),
                vec![
                    pass(62_000),
                    stand(&["w4"], &["w4"]),
                    Action::Extra(Extra::Watching(true)),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the watcher goes shortly before a listing, and the event of a save is lost",
            after(
                after(
                    vec![
                        Action::Rest,
                        Action::Advance { ms: 280_000 },
                        Action::Extra(Extra::Watching(false)),
                    ],
                    lost(),
                ),
                vec![
                    pass(25_000),
                    stand(&["w4"], &["w4"]),
                    Action::Extra(Extra::Watching(true)),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the feed begins again while a write is open, then a stop after the exchange",
            after(restarted(), vec![CRASH, Action::Rest]),
        ),
        both(
            "the feed begins again while a write is open, then a stop after the save of the record",
            after(after(restarted(), record()), vec![CRASH, Action::Rest]),
        ),
        // No write saves the store here, so only the restart of the feed does.
        both(
            "the folder of the vault is gone, and the only event of an edit is lost with the feed, then a stop",
            vec![
                Action::Rest,
                Action::FolderGone,
                holon(HolonOp::Edit, 0),
                Action::Lose { at: 0 },
                pass(20_000),
                Action::Extra(Extra::StoreSaved),
                CRASH,
                Action::Rest,
            ],
        ),
        both(
            "a line of the page is damaged, and the only event of an edit is lost with the feed, then a stop",
            vec![
                Action::Rest,
                Action::DamagePage {
                    at: 1,
                    lines_gone: false,
                },
                holon(HolonOp::Edit, 0),
                Action::Lose { at: 0 },
                pass(20_000),
                Action::Extra(Extra::StoreSaved),
                CRASH,
                Action::Rest,
            ],
        ),
        // The file does not show the value, so no write saves the store.
        both(
            "the only event of a hidden value is lost with the feed",
            after(hidden_told_by_the_feed(), vec![Action::Rest]),
        ),
        both(
            "the only event of a hidden value is lost with the feed, and the save of the store takes 5 s",
            after(
                hidden_told_by_the_feed(),
                vec![
                    Action::Extra(Extra::Slow {
                        calls: &[(Kind::Save, 5_000)],
                        ms: 20_000,
                        most: usize::MAX,
                    }),
                    Action::Extra(Extra::RestsWithoutFailure),
                    Action::Rest,
                ],
            ),
        ),
    ]
}

/// Calls that end good after the time limit of the core.
fn calls_that_end_late() -> Vec<Example> {
    const ANY: usize = usize::MAX;
    let slow = |calls, ms, most| Action::Extra(Extra::Slow { calls, ms, most });
    // The next save in the file has values to follow.
    let to_the_follow = || {
        vec![
            holon(HolonOp::SetShown, 0),
            Action::Rest,
            open(0),
            typed(0, TextOp::Edit, 1),
            save(0),
            Action::RunUntil(Kind::Follow),
        ]
    };
    let mut cases = Vec::new();
    for (name, calls) in [
        (
            "each Follow ends after 12 s, and the user edits the file",
            &[(Kind::Follow, 12_000)],
        ),
        (
            "each Follow ends after 20 s, and the user edits the file",
            &[(Kind::Follow, 20_000)],
        ),
    ] {
        cases.push(both(
            name,
            after(
                to_the_follow(),
                vec![
                    slow(calls, 11_500, 0),
                    typed(0, TextOp::Edit, 0),
                    save(0),
                    slow(calls, 10_000, 1),
                    Action::Arrived,
                    slow(calls, 60_000, ANY),
                    Action::Extra(Extra::RestsWithoutFailure),
                    Action::Rest,
                    Action::Extra(Extra::RowsFollowed),
                ],
            ),
        ));
    }
    cases.push(both(
        "a Follow fails, then a write of the same file ends good",
        after(
            to_the_follow(),
            vec![
                Action::ReleaseKind {
                    kind: Kind::Follow,
                    fault: Fault::Before,
                },
                holon(HolonOp::Edit, 0),
                slow(&[(Kind::Follow, 9_000)], 4_000, 0),
                Action::Arrived,
                Action::Extra(Extra::FailureTold),
                Action::Extra(Extra::Pass { ms: 20_000 }),
                Action::Extra(Extra::RestsWithoutFailure),
                Action::Rest,
            ],
        ),
    ));
    let lists: &[(Kind, u64)] = &[(Kind::List, 70_000)];
    cases.push((
        "each listing ends after 70 s",
        Start::FileOnly,
        vec![
            Action::AtOnce,
            slow(lists, 65_000, 0),
            Action::Extra(Extra::ToldCannotRead),
            slow(lists, 235_000, 2),
            Action::Arrived,
            Action::Rest,
        ],
        Want::Nothing,
    ));
    for (name, calls) in [
        ("each save of the store takes 33 s", &[(Kind::Save, 33_000)]),
        ("each save of the store takes 40 s", &[(Kind::Save, 40_000)]),
        (
            "each save of the records takes 33 s",
            &[(Kind::SaveRecords, 33_000)],
        ),
        (
            "each save of the records takes 40 s",
            &[(Kind::SaveRecords, 40_000)],
        ),
    ] {
        cases.push(both(
            name,
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 0),
                slow(calls, 10_000, 0),
                holon(HolonOp::Edit, 1),
                slow(calls, 1_440_000, ANY),
                Action::Extra(Extra::RestsWithoutFailure),
                Action::Arrived,
                Action::Rest,
            ],
        ));
    }
    let fails = || Action::Extra(Extra::WaitingSavesFail { ms: 1_000 });
    // Each save lands, and only its retry beside it ends with an error.
    let lands = |mut first: Vec<Action>, calls| {
        first.extend([
            fails(),
            slow(calls, 200_000, 3),
            Action::Extra(Extra::RestsWithoutFailure),
            Action::Rest,
        ]);
        first
    };
    let store: &[(Kind, u64)] = &[(Kind::Save, 40_000)];
    cases.push(both(
        "a save of the store takes 40 s, and its retry ends with an error after 1 s",
        lands(vec![Action::Rest, Action::Extra(Extra::FeedAgain)], store),
    ));
    let records: &[(Kind, u64)] = &[(Kind::SaveRecords, 40_000)];
    let note = vec![
        Action::Rest,
        open(1),
        typed(1, TextOp::Delete, 1),
        holon(HolonOp::Edit, 1),
        save(1),
        Action::Rest,
    ];
    cases.push(both(
        "a save of the records takes 40 s, and its retry ends with an error after 1 s",
        lands(
            after(
                note,
                vec![
                    Action::Extra(Extra::Reads(What::PutBack)),
                    Action::Extra(Extra::ClosesRead),
                ],
            ),
            records,
        ),
    ));
    cases.push(both(
        "a write in which each save of the store takes 40 s and each retry ends with an error, then the disk is fast",
        vec![
            Action::Rest,
            fails(),
            holon(HolonOp::Edit, 0),
            slow(store, 600_000, ANY),
            Action::Extra(Extra::Pass { ms: 400_000 }),
            Action::Extra(Extra::RestsWithoutFailure),
            Action::Extra(Extra::WordsStand { store: &["w4"], file: &["w4"] }),
            Action::Rest,
        ],
    ));
    // Too slow for a job that saves: the edits wait until the disk is
    // fast.
    for (name, calls) in [
        (
            "each save of the store takes 80 s, then the disk is fast again",
            &[(Kind::Save, 80_000)],
        ),
        (
            "each save of the records takes 80 s, then the disk is fast again",
            &[(Kind::SaveRecords, 80_000)],
        ),
    ] {
        cases.push(both(
            name,
            vec![
                Action::Rest,
                open(0),
                holon(HolonOp::Edit, 0),
                slow(calls, 10_000, 0),
                holon(HolonOp::Edit, 1),
                typed(0, TextOp::Edit, 2),
                save(0),
                slow(calls, 1_440_000, ANY),
                Action::Extra(Extra::WordsStand {
                    store: &["w4", "w5"],
                    file: &["w6"],
                }),
                Action::Extra(Extra::Pass { ms: 1_300_000 }),
                Action::Extra(Extra::RestsWithoutFailure),
                Action::Arrived,
                Action::Extra(Extra::WordsStand {
                    store: &["w4", "w5", "w6"],
                    file: &["w4", "w5", "w6"],
                }),
                Action::Rest,
            ],
        ));
    }
    let store: &[(Kind, u64)] = &[(Kind::Save, 33_000)];
    let hangs: &[(Kind, u64)] = &[(Kind::Save, 600_000)];
    cases.push(both(
        "the saves of the store are slow, then fast, then one hangs and is told after 10 s",
        vec![
            Action::Rest,
            holon(HolonOp::Edit, 0),
            slow(store, 600_000, ANY),
            Action::Arrived,
            holon(HolonOp::Edit, 1),
            Action::Rest,
            holon(HolonOp::Edit, 0),
            slow(hangs, 12_000, 0),
            Action::Extra(Extra::FailureTold),
            Action::Rest,
        ],
    ));
    cases.push(both(
        "the folder of the vault is gone, and a save of the store fails",
        vec![
            Action::Rest,
            Action::FolderGone,
            Action::Extra(Extra::Pass { ms: 310_000 }),
            Action::Extra(Extra::OnlyVaultNotThere),
            holon(HolonOp::Edit, 0),
            Action::ReleaseKind {
                kind: Kind::Save,
                fault: Fault::Before,
            },
            Action::Extra(Extra::FailureTold),
            Action::Extra(Extra::FolderBack),
            Action::Rest,
        ],
    ));
    let saves: &[(Kind, u64)] = &[(Kind::Save, 33_000), (Kind::SaveRecords, 33_000)];
    cases.push(both(
        "each save of the store and of the records takes 33 s",
        vec![
            Action::Rest,
            open(0),
            holon(HolonOp::Edit, 0),
            slow(saves, 10_000, 0),
            holon(HolonOp::Edit, 1),
            typed(0, TextOp::Edit, 2),
            save(0),
            slow(saves, 1_440_000, ANY),
            Action::Extra(Extra::RestsWithoutFailure),
            Action::Arrived,
            Action::Extra(Extra::WordsStand {
                store: &["w4", "w5", "w6"],
                file: &["w4", "w5", "w6"],
            }),
            Action::Rest,
        ],
    ));
    let list: &[(Kind, u64)] = &[(Kind::List, 12_000), (Kind::Read, 9_000)];
    for (name, first) in [
        (
            "a look at a file hangs beside the first listing, and a page has no file",
            Fault::None,
        ),
        (
            "a listing fails, then a look at a file hangs beside the next one, and a page has no file",
            Fault::Before,
        ),
    ] {
        let mut steps = vec![
            Action::AtOnce,
            Action::Extra(Extra::SecondPage),
            open(0),
            typed(0, TextOp::Edit, 0),
        ];
        steps.extend((first != Fault::None).then_some(Action::ReleaseKind {
            kind: Kind::List,
            fault: first,
        }));
        steps.extend([
            save(0),
            slow(list, 1_000, 0),
            Action::ReleaseKind {
                kind: Kind::Read,
                fault: Fault::Hang,
            },
            slow(&[(Kind::List, 12_000)], 25_000, ANY),
            Action::Extra(Extra::FilesOf {
                page: "p2",
                files: 1,
            }),
            Action::Rest,
        ]);
        cases.push(both(name, steps));
    }
    cases.push(both(
        "a look finds the folder of the vault gone while a listing is open, then the listing ends good",
        vec![
            Action::Rest,
            open(0),
            typed(0, TextOp::Edit, 0),
            Action::Advance { ms: 302_000 },
            Action::RunUntil(Kind::List),
            save(0),
            slow(&[(Kind::List, 50_000), (Kind::Read, 9_000)], 1_000, 0),
            Action::FolderGone,
            release(Kind::Read),
            Action::Extra(Extra::FolderBack),
            release(Kind::List),
            Action::Extra(Extra::OnlyVaultNotThere),
            Action::Rest,
        ],
    ));
    cases.push(both(
        "a look finds the folder of the vault gone while a listing hangs, then the listing ends good",
        vec![
            Action::Rest,
            open(0),
            typed(0, TextOp::Edit, 0),
            // The next listing is due 5 minutes after the last one.
            Action::Advance { ms: 302_000 },
            Action::RunUntil(Kind::List),
            // The listing passes its time limit of 60 s.
            slow(&[(Kind::List, 80_000)], 65_000, 0),
            save(0),
            slow(&[(Kind::List, 80_000), (Kind::Read, 9_000)], 1_000, 0),
            Action::FolderGone,
            release(Kind::Read),
            Action::Extra(Extra::FolderBack),
            release(Kind::List),
            Action::Extra(Extra::OnlyVaultNotThere),
            Action::Rest,
        ],
    ));
    cases
}

/// The three random reds of the run all1 on 99cda2c9.
fn answers_and_refusals() -> Vec<Example> {
    let broken = || vec![open(0), typed(0, TextOp::Garble, 0), save(0)];
    let asked = |then: Vec<Action>| after(broken(), after(vec![Action::Settle], then));
    let damage = || Action::DamagePage {
        at: 0,
        lines_gone: false,
    };
    let rests = || {
        vec![
            Action::Extra(Extra::Pass { ms: 10_000 }),
            Action::Extra(Extra::JobsWithin {
                ms: 60_000,
                most: 0,
            }),
            Action::Extra(Extra::ToldDamaged),
            Action::Extra(Extra::Asks),
            Action::Rest,
        ]
    };
    let failed = |fault| Action::ReleaseKind {
        kind: Kind::SaveRecords,
        fault,
    };
    vec![
        both(
            "a file loses its page id before its first read, beside an edit in Holon",
            vec![
                Action::AtOnce,
                holon(HolonOp::Edit, 0),
                Action::CutSlots,
                open(0),
                typed(0, TextOp::Garble, 0),
                late(0),
                Action::Rest,
            ],
        ),
        both(
            "the save of the records of an answer fails, then a stop",
            asked(vec![
                FIRST_ANSWER,
                failed(Fault::Before),
                Action::Stop,
                Action::Settle,
                Action::Extra(Extra::Asks),
                Action::Rest,
            ]),
        ),
        both(
            "the save of the records of an answer lands and fails, then a stop",
            asked(vec![
                FIRST_ANSWER,
                failed(Fault::After),
                Action::Stop,
                Action::Rest,
            ]),
        ),
        both(
            "the kept copy of an answer fails, then a stop",
            asked(vec![
                FIRST_ANSWER,
                Action::ReleaseKind {
                    kind: Kind::Keep,
                    fault: Fault::Before,
                },
                Action::Stop,
                Action::Settle,
                Action::Extra(Extra::Asks),
                Action::Rest,
            ]),
        ),
        both(
            "the kept copy of an answer lands and its job ends well, then a stop",
            asked(vec![
                FIRST_ANSWER,
                release(Kind::Keep),
                Action::Settle,
                Action::Stop,
                Action::Settle,
                Action::Extra(Extra::NoQuestion),
                Action::Rest,
            ]),
        ),
        both(
            "the page is damaged before the job of an answer reads it",
            asked(after(vec![FIRST_ANSWER, damage()], rests())),
        ),
        both(
            "Holon edits and the page is damaged before the job of an answer reads it",
            asked(after(
                vec![FIRST_ANSWER, holon(HolonOp::Edit, 1), damage()],
                rests(),
            )),
        ),
    ]
}

pub const CLOSED_COPY_OF_A_SLOT: &str =
    "the user closes the notice of the copy with the last word of a slot, and an older word comes";

/// This word is on both sides.
fn newest(word: &'static str) -> Action {
    let words: &'static [&'static str] = Box::leak(Box::new([word]));
    Action::Extra(Extra::WordsStand {
        store: words,
        file: words,
    })
}

/// While the page is damaged, the old programs save line `at` into both slots,
/// and `ms` later the first one saves it again. Then the damage ends
///.
pub fn first_slot_saved_last(at: usize, ms: u64) -> Vec<Action> {
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let edit = |buffer| [typed(buffer, TextOp::Edit, at), late(buffer)];
    let mut steps = two_slots();
    steps.extend([Action::Rest, damage()]);
    steps.extend(edit(0));
    steps.push(pass(2_000));
    steps.extend(edit(1));
    steps.push(pass(ms));
    steps.extend(edit(0));
    // The second one ends the damage.
    steps.extend([
        Action::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
        damage(),
    ]);
    steps
}

/// While the page is damaged, program `first` and then the other one save line
/// `at` into their slots. Program 0 shows line 2 without its id. `over_page`:
/// this one then saves the page.
fn one_line_in_two_slots(first: usize, at: usize, over_page: Option<usize>) -> Vec<Action> {
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let edit = |buffer| [typed(buffer, TextOp::Edit, at), late(buffer)];
    let mut steps = after(vec![Action::AtOnce], two_slots());
    steps.extend([Action::Rest, damage()]);
    steps.extend(edit(first));
    steps.push(pass(2_000));
    steps.extend(edit(1 - first));
    steps.extend([pass(310_000), damage()]);
    steps.extend(over_page.map(save));
    steps.push(Action::Rest);
    steps
}

/// The second program has the id of the first line two times in the page.
fn pasted_beside_two_slots(ms: u64) -> Vec<Action> {
    let paste = Action::Type {
        buffer: 1,
        op: TextOp::Paste,
        at: 0,
        other: 2,
    };
    after(
        after(vec![Action::AtOnce], first_slot_saved_last(2, ms)),
        vec![paste, save(1), Action::Rest],
    )
}

/// A program has a file at the path of a page without a file for a while.
pub fn file_at_a_free_path(cut: bool, ms: u64) -> Vec<Action> {
    vec![
        Action::AtOnce,
        Action::RunUntil(Kind::Read),
        Action::Extra(Extra::FileText { cut }),
        Action::ReleaseKind {
            kind: Kind::Read,
            fault: Fault::None,
        },
        Action::Extra(Extra::FileTextGoes),
        Action::Extra(Extra::Pass { ms }),
    ]
}

/// The slow listing finds that the path is free again.
fn unlisted_file_at_the_path(look: bool, page: bool) -> Vec<Action> {
    vec![
        Action::AtOnce,
        Action::Extra(Extra::OtherFile { look, page }),
        Action::Extra(Extra::Pass { ms: 200_000 }),
        Action::Extra(Extra::NoPathTold),
        Action::Extra(Extra::FileTextGoes),
        Action::Extra(Extra::Pass { ms: 310_000 }),
        Action::Extra(Extra::FilesOf {
            page: "p1",
            files: 1,
        }),
        Action::Rest,
    ]
}

/// The vault comes back after an edit, and its folder cannot be listed.
/// `no_read`: nobody can read the file of the page either.
pub fn back_without_a_list(no_read: bool, ms: u64) -> Vec<Action> {
    let mut steps = vec![
        Action::Rest,
        Action::FolderGone,
        holon(HolonOp::Edit, 0),
        Action::Extra(Extra::Pass { ms: 20_000 }),
        Action::Extra(Extra::OnlyVaultNotThere),
        Action::Extra(Extra::FolderBack),
        Action::Odd(super::case::Odd::PartUnreadable),
        Action::Extra(Extra::Pass { ms }),
    ];
    if no_read {
        steps.insert(1, Action::Extra(Extra::PageUnreadable));
    }
    steps
}

/// No code can write the edit before the stop: the next start
/// does it.
fn stops_that_cannot_write() -> Vec<Example> {
    let then_written = || {
        vec![
            Action::Stop,
            Action::Rest,
            Action::Extra(Extra::WordsStand {
                store: &["w4"],
                file: &["w4"],
            }),
        ]
    };
    let no_read = vec![
        Action::Rest,
        Action::Extra(Extra::PageUnreadable),
        holon(HolonOp::Edit, 0),
        Action::Extra(Extra::Pass { ms: 1_000 }),
    ];
    vec![
        both(
            "a stop while nobody can read the file",
            after(no_read, then_written()),
        ),
        both(
            "a stop as soon as the vault is back, and nobody can read the file",
            after(back_without_a_list(true, 0), then_written()),
        ),
        both(
            "a stop as soon as the vault is back, before its next listing",
            after(back_without_a_list(false, 0), then_written()),
        ),
    ]
}

/// Only a good listing tells that these waits are over (navigator 21).
fn waits_that_a_listing_ends() -> Vec<Example> {
    let page_only = |name, steps| (name, Start::PageOnly, steps, Want::Nothing);
    // Before the rest: a rest after a hang waits for the slow listing.
    let file_after_a_minute = || {
        vec![
            Action::Extra(Extra::Pass { ms: 62_000 }),
            Action::Extra(Extra::FilesOf {
                page: "p1",
                files: 1,
            }),
            Action::Rest,
        ]
    };
    let short = |cut, ms| {
        after(
            file_at_a_free_path(cut, ms),
            vec![
                Action::Rest,
                Action::Extra(Extra::FilesOf {
                    page: "p1",
                    files: 1,
                }),
            ],
        )
    };
    let file_for_a_while = |cut| {
        after(
            file_at_a_free_path(cut, 620_000),
            vec![
                Action::Extra(Extra::FilesOf {
                    page: "p1",
                    files: 1,
                }),
                Action::Rest,
            ],
        )
    };
    vec![
        (
            "a file stands at the path of a page without a file and goes again",
            Start::PageOnly,
            file_for_a_while(false),
            Want::Nothing,
        ),
        (
            "a cut file stands at the path of a page without a file and goes again",
            Start::PageOnly,
            file_for_a_while(true),
            Want::Nothing,
        ),
        page_only(
            "a file goes from the path of a page without a file after 2 s, and nothing more comes",
            short(false, 2_000),
        ),
        page_only(
            "a file goes from the path of a page without a file after 30 s, and nothing more comes",
            short(false, 30_000),
        ),
        page_only(
            "a file that a look shows and no listing has the path of a page",
            unlisted_file_at_the_path(true, false),
        ),
        page_only(
            "a file of another page that a look shows and no listing has the path of a page",
            unlisted_file_at_the_path(true, true),
        ),
        page_only(
            "a file that no look and no listing shows has the path of a page",
            unlisted_file_at_the_path(false, false),
        ),
        page_only(
            "a page without a file gets its file within 5 s",
            vec![
                Action::Extra(Extra::Pass { ms: 5_000 }),
                Action::Extra(Extra::FilesOf {
                    page: "p1",
                    files: 1,
                }),
                Action::Rest,
            ],
        ),
        page_only(
            "nobody can read the path at the first write of a page, 1 s later the disk is good",
            after(
                vec![
                    Action::AtOnce,
                    Action::Extra(Extra::PageUnreadable),
                    Action::RunUntil(Kind::Read),
                    Action::ReleaseKind {
                        kind: Kind::Read,
                        fault: Fault::None,
                    },
                    Action::Extra(Extra::Pass { ms: 1_000 }),
                    Action::Extra(Extra::PageReadable),
                ],
                file_after_a_minute(),
            ),
        ),
        page_only(
            "the first write of a page read a file that goes, and the listing ends before this write",
            after(
                vec![
                    Action::AtOnce,
                    Action::RunUntil(Kind::Read),
                    Action::Extra(Extra::FileText { cut: false }),
                    Action::ReleaseKind {
                        kind: Kind::Read,
                        fault: Fault::Hang,
                    },
                    Action::Extra(Extra::FileTextGoes),
                    Action::ReleaseKind {
                        kind: Kind::List,
                        fault: Fault::None,
                    },
                    Action::Extra(Extra::HungEnds),
                ],
                file_after_a_minute(),
            ),
        ),
        page_only(
            "a cut file goes from the path of a page without a file after 2 s, and nothing more comes",
            short(true, 2_000),
        ),
        both(
            "the vault comes back, and the folder of the file cannot be listed",
            after(
                back_without_a_list(false, 310_000),
                vec![
                    Action::Extra(Extra::WordsStand {
                        store: &["w4"],
                        file: &["w4"],
                    }),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the vault comes back, and nobody can list the folder or read the file",
            after(
                back_without_a_list(true, 310_000),
                vec![Action::Extra(Extra::CannotReadTold), Action::Rest],
            ),
        ),
    ]
}

/// A later write into a slot that is no later save of the line: the same text
/// again, or a blank text.
fn slot_writes_that_save_no_line() -> Vec<Example> {
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let edit = |buffer| [typed(buffer, TextOp::Edit, 1), late(buffer)];
    let mut long_ago = after(two_slots(), vec![Action::Rest]);
    long_ago.extend(edit(0));
    long_ago.push(pass(308_000));
    long_ago.extend(edit(1));
    long_ago.push(pass(10_000));
    let mut just_taken = after(first_slot_saved_last(1, 10_000), vec![pass(5_000)]);
    just_taken.extend(edit(1));
    just_taken.push(pass(5_000));
    vec![
        both(
            "a program saves the same text again after a new text went into another slot, 310 s later",
            after(long_ago, vec![late(0), Action::Rest, newest("w7")]),
        ),
        both(
            "a program saves the same text again after a new text went into another slot",
            after(
                just_taken.clone(),
                vec![late(0), Action::Rest, newest("w9")],
            ),
        ),
        both(
            "a program empties its slot after a new text went into another slot",
            after(
                just_taken,
                vec![
                    Action::Extra(Extra::Blank { buffer: 0 }),
                    late(0),
                    Action::Rest,
                    newest("w9"),
                ],
            ),
        ),
    ]
}

/// While a page cannot be read, no job runs for it again and again.
fn damaged_page_rests() -> Vec<Example> {
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let jobs = |ms, most| Action::Extra(Extra::JobsWithin { ms, most });
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    // A change of the page in the store gives one more try.
    let rests = |mut first: Vec<Action>| {
        first.extend([
            pass(10_000),
            jobs(20_000, 0),
            holon(HolonOp::Edit, 0),
            jobs(20_000, 1),
        ]);
        first.extend([Action::Extra(Extra::ToldDamaged), Action::Rest]);
        first
    };
    vec![
        both(
            "a damaged page with a new text in its file rests",
            rests(vec![
                Action::Rest,
                damage(),
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
            ]),
        ),
        (
            "a damaged page whose last sync is not known rests",
            Start::BaseNotKnown,
            rests(vec![
                Action::AtOnce,
                damage(),
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
            ]),
            Want::Nothing,
        ),
        both(
            "a damaged page with a new text in a slot rests",
            after(
                slot_open(),
                rests(vec![
                    damage(),
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    pass(10_000),
                    Action::Extra(Extra::SlotLooksWithin {
                        ms: 600_000,
                        most: 3,
                    }),
                ]),
            ),
        ),
        both(
            "of two slots the one saved first is saved again 10 s later, then the damage ends",
            after(
                first_slot_saved_last(1, 10_000),
                vec![Action::Rest, newest("w8")],
            ),
        ),
        both(
            "two programs save a line that Holon changed after both opened the page",
            after(
                first_slot_saved_last(0, 0),
                vec![Action::Rest, newest("w5")],
            ),
        ),
        both(
            "two programs save one line, and the last one shows it without an id",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 0)),
                vec![holon(HolonOp::Edit, 0), Action::Rest, newest("w8")],
            ),
        ),
        both(
            "of two slots the one saved first is saved again at once, then the damage ends",
            after(
                first_slot_saved_last(1, 0),
                vec![Action::Rest, newest("w8")],
            ),
        ),
        both(
            "of two slots the older one is saved again into the page",
            after(
                first_slot_saved_last(1, 0),
                vec![save(1), Action::Rest, newest("w7")],
            ),
        ),
        both(
            "of two slots the older one is saved again into itself before a read",
            after(
                first_slot_saved_last(1, 0),
                vec![late(1), Action::Rest, newest("w7")],
            ),
        ),
        both(
            "a program that never read a taken word saves its last text over it in the page",
            after(
                first_slot_saved_last(1, 0),
                vec![Action::Settle, save(1), Action::Rest, newest("w7")],
            ),
        ),
        both(
            "a save in two halves ends over the save of another program",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    Action::Undo { buffer: 0 },
                    Action::Save {
                        buffer: 1,
                        how: SaveHow::DeleteCreate,
                    },
                    save(0),
                    Action::Rest,
                    newest("w7"),
                ],
            ),
        ),
        both(
            "an old buffer that never read a word saves its old text over it in the page",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    open(0),
                    save(1),
                    Action::Settle,
                    late(0),
                    Action::Rest,
                    newest("w5"),
                ],
            ),
        ),
        both(
            "a program takes its edit back in its slot beside an edit in Holon",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    Action::Undo { buffer: 1 },
                    late(1),
                    Action::Rest,
                    newest("w5"),
                ],
            ),
        ),
        both(
            "two programs save one line, one without its id, then a crash",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 0)),
                vec![Action::Crash { back: 0 }, Action::Rest, newest("w8")],
            ),
        ),
        both(
            "two programs save one line, one without its id, then a stop",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 0)),
                vec![Action::Stop, Action::Rest, newest("w8")],
            ),
        ),
        both(
            "a program saves a line without its id late into its slot, then into the page",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 0)),
                vec![save(0), Action::Rest],
            ),
        ),
        both(
            "the store did not save a value that the file shows in part, then a crash",
            vec![
                open(2),
                holon(HolonOp::Edit, 0),
                typed(2, TextOp::SetShown, 7),
                save(2),
                holon(HolonOp::SetPart, 1),
                Action::Odd(super::case::Odd::SecondName),
                Action::Crash { back: 0 },
                Action::Rest,
            ],
        ),
        both(
            "a page is cut in a letter beside a slot that nobody read",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    late(1),
                    holon(HolonOp::Delete, 3),
                    Action::CutSlots,
                    Action::Settle,
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the look at a slot with a new text hangs",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(0, 0)),
                vec![
                    Action::ReleaseKind {
                        kind: Kind::Read,
                        fault: Fault::Before,
                    },
                    Action::Advance { ms: 600_100 },
                    Action::Release {
                        at: 0,
                        fault: Fault::None,
                    },
                    Action::Release {
                        at: 1,
                        fault: Fault::Hang,
                    },
                    Action::Rest,
                ],
            ),
        ),
        both(
            "an old text of the page is saved over the slot of one program, the slot of another one is older",
            after(
                first_slot_saved_last(1, 0),
                vec![open(0), Action::Settle, save(0), Action::Rest],
            ),
        ),
        both(
            "an outside edit makes a line bold beside a plain edit in Holon (text and marks)",
            vec![
                Action::Rest,
                open(0),
                typed(0, TextOp::EditBold, 0),
                holon(HolonOp::Edit, 0),
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "an outside edit makes a bold line plain beside a bold edit in Holon (text and marks)",
            vec![
                holon(HolonOp::EditBold, 0),
                Action::Rest,
                open(0),
                typed(0, TextOp::Edit, 0),
                holon(HolonOp::EditBold, 0),
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a person deletes the file, then an old window saves its old text",
            vec![
                open(0),
                open(1),
                typed(1, TextOp::Edit, 1),
                save(1),
                Action::Settle,
                holon(HolonOp::Edit, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                typed(0, TextOp::Edit, 0),
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a program takes its word out again, then the page and the file go",
            vec![
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                Action::RunUntil(Kind::View),
                typed(0, TextOp::Edit, 1),
                save(0),
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        both(
            "an old window brings a deleted line back, then the page and the file go",
            vec![
                open(1),
                open(0),
                typed(0, TextOp::Delete, 1),
                save(0),
                Action::Rest,
                save(1),
                Action::RunUntil(Kind::View),
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        both(
            "a follow fails, then the page and the file go",
            vec![
                holon(HolonOp::SetShown, 0),
                Action::Rest,
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                Action::ReleaseKind {
                    kind: Kind::Follow,
                    fault: Fault::Before,
                },
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        both(
            "a line that the format cannot write, on a page whose file a person deleted",
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 1),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                holon(HolonOp::EditBad, 1),
                Action::Rest,
            ],
        ),
        both(
            "an answered text is saved again, then the page and the file go",
            vec![
                Action::Rest,
                open(0),
                typed(0, TextOp::Garble, 0),
                save(0),
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                save(0),
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        both(
            "a kept copy fails, and another program saves over the slot",
            keep_then_saved(Fault::Before),
        ),
        both(
            "a kept copy ends well, and another program saves over the slot",
            keep_then_saved(Fault::None),
        ),
        both(
            "two cut writes of programs take the end of a word",
            cut_writes(2),
        ),
        both(
            "a cut write of a program leaves the word whole",
            cut_writes(1),
        ),
        both(
            "a program takes its text without an outline out again, then the page and the file go",
            vec![
                Action::DeletePage,
                open(0),
                typed(0, TextOp::Garble, 2),
                save(0),
                Action::Settle,
                Action::Undo { buffer: 0 },
                typed(0, TextOp::Edit, 2),
                save(0),
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        both(
            "a person deletes the file, then a window that read the word of Holon saves",
            vec![
                Action::Settle,
                holon(HolonOp::Edit, 0),
                Action::Rest,
                open(0),
                holon(HolonOp::Edit, 1),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                typed(0, TextOp::Edit, 2),
                save(0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w4")),
            ],
        ),
        both(
            "an old window saves without the synced keyword of Holon",
            vec![
                open(0),
                holon(HolonOp::SetTask, 0),
                Action::Settle,
                typed(0, TextOp::Edit, 1),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::Finish { buffer: 0 },
                Action::Rest,
            ],
        ),
        both(
            "a program saves a new line, Holon deletes the page and a person the file",
            vec![
                open(0),
                typed(0, TextOp::Add, 0),
                save(0),
                Action::DeletePage,
                Action::DeleteFile,
                Action::Rest,
            ],
        ),
        both(
            "Holon and an outside edit set another keyword, only the one of the file has another category",
            vec![
                holon(HolonOp::SetTask, 0),
                Action::Rest,
                open(0),
                typed(0, TextOp::SetTask, 0),
                holon(HolonOp::SetTask, 0),
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a stop after a write, the user takes the edit back in Holon, a program deletes the line",
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 1),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::SaveRecords),
                CRASH,
                holon(HolonOp::FirstText, 1),
                open(0),
                typed(0, TextOp::Delete, 1),
                save(0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w2")),
            ],
        ),
        both(
            "a stop after a write, the user takes the edit back in Holon, a program types over the line",
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 2),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                Action::RunUntil(Kind::SaveRecords),
                CRASH,
                holon(HolonOp::FirstText, 2),
                open(0),
                typed(0, TextOp::Edit, 2),
                save(0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w3")),
            ],
        ),
        both(
            "a stop before an edit is written, the user takes the edit back in Holon, a program deletes the line",
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 1),
                Action::RunUntil(Kind::Change),
                CRASH,
                holon(HolonOp::FirstText, 1),
                open(0),
                typed(0, TextOp::Delete, 1),
                save(0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w2")),
            ],
        ),
        both(
            "a stop before an edit is written, the user takes the edit back in Holon, a program types over the line",
            vec![
                Action::Rest,
                holon(HolonOp::Edit, 2),
                Action::RunUntil(Kind::Change),
                CRASH,
                holon(HolonOp::FirstText, 2),
                open(0),
                typed(0, TextOp::Edit, 2),
                save(0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w3")),
            ],
        ),
        both(
            "a stop before a deletion is written, the user brings the line back, a program types over it",
            vec![
                Action::Rest,
                holon(HolonOp::Delete, 2),
                Action::RunUntil(Kind::Change),
                CRASH,
                holon(HolonOp::BringBack, 0),
                open(0),
                typed(0, TextOp::Edit, 2),
                save(0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w3")),
            ],
        ),
        both(
            "a line of the file has a property with the name of the typed field content",
            vec![
                open(0),
                Action::Type {
                    buffer: 0,
                    op: TextOp::TypedName,
                    at: 0,
                    other: 0,
                },
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a line of the file has a property with the name of the typed field content_type",
            vec![
                open(0),
                Action::Type {
                    buffer: 0,
                    op: TextOp::TypedName,
                    at: 0,
                    other: 1,
                },
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a line of the file has a property with the name of the typed field marks",
            vec![
                open(0),
                Action::Type {
                    buffer: 0,
                    op: TextOp::TypedName,
                    at: 0,
                    other: 2,
                },
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a line of the file has a property with the name of the typed field tags",
            vec![
                open(0),
                Action::Type {
                    buffer: 0,
                    op: TextOp::TypedName,
                    at: 0,
                    other: 3,
                },
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a line of the file has a property with the name of the typed field block_type",
            vec![
                open(0),
                Action::Type {
                    buffer: 0,
                    op: TextOp::TypedName,
                    at: 0,
                    other: 4,
                },
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "of two slots the one saved first is saved again 310 s later, then the damage ends",
            after(
                first_slot_saved_last(1, 310_000),
                vec![Action::Rest, newest("w8")],
            ),
        ),
        both(
            "the same, with a read before the rest and no job that hangs",
            after(
                first_slot_saved_last(1, 310_000),
                vec![
                    Action::RunUntil(Kind::Read),
                    Action::Settle,
                    Action::Rest,
                    newest("w8"),
                ],
            ),
        ),
        both(
            "of two slots a program saves the first one each 0.5 s after the damage ended",
            after(
                first_slot_saved_last(1, 10_000),
                vec![
                    Action::Extra(Extra::Stream {
                        buffer: 0,
                        at: 1,
                        times: 20,
                    }),
                    Action::Rest,
                    newest("w28"),
                ],
            ),
        ),
        both(
            "a take-in is awaited while the page is damaged, with a new text in a slot (all2)",
            after(
                slot_open(),
                vec![
                    damage(),
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Action::Maybe(&Action::RunUntil(Kind::Apply)),
                    Action::Extra(Extra::ToldDamaged),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the page is damaged after the Apply of a take-in landed",
            vec![
                Action::Rest,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Action::RunUntil(Kind::Apply),
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 0),
                Action::DamagePage {
                    at: 0,
                    lines_gone: false,
                },
                pass(10_000),
                Action::Extra(Extra::ToldDamaged),
                Action::Rest,
            ],
        ),
        both(
            "the damage after the Apply of a take-in ends, and Holon edits the line that it wrote",
            vec![
                Action::Rest,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Action::RunUntil(Kind::Apply),
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::None,
                },
                Action::DamagePage {
                    at: 0,
                    lines_gone: false,
                },
                pass(10_000),
                Action::Extra(Extra::ToldDamaged),
                // The second one ends the damage.
                Action::DamagePage {
                    at: 0,
                    lines_gone: false,
                },
                holon(HolonOp::Edit, 0),
                Action::Rest,
                Action::Extra(Extra::WordsStand {
                    store: &["w5"],
                    file: &["w5"],
                }),
                Action::Extra(Extra::NoNotice),
            ],
        ),
        (
            "a take-in puts the deleted damaged line back",
            Start::PageOnly,
            vec![
                Action::Settle,
                holon(HolonOp::Move, 1),
                open(1),
                Action::Settle,
                Action::Crash { back: 1 },
                Action::DamagePage {
                    at: 4,
                    lines_gone: false,
                },
                save(1),
                holon(HolonOp::Delete, 2),
                pass(10_000),
                Action::Extra(Extra::ToldDamaged),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "Holon deletes the damaged line, and the page is written again (all2)",
            vec![
                Action::Rest,
                damage(),
                pass(10_000),
                Action::Extra(Extra::ToldDamaged),
                holon(HolonOp::Delete, 0),
                Action::RunUntil(Kind::Change),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                Action::Rest,
            ],
        ),
    ]
}

/// A line of the page cannot be read for some steps.
fn damaged_page() -> Vec<Example> {
    let damage = |at, lines_gone| Action::DamagePage { at, lines_gone };
    let told = || {
        [
            Action::Extra(Extra::Pass { ms: 10_000 }),
            Action::Extra(Extra::ToldDamaged),
        ]
    };
    let then = |mut first: Vec<Action>| {
        first.extend(told());
        first.extend([Action::Rest, Action::Rest]);
        first
    };
    let edit = |at| vec![open(0), typed(0, TextOp::Edit, at), save(0)];
    let crash = Action::Crash { back: 0 };
    vec![
        both(
            "a line of the page is damaged, the user edits another one",
            then(after(vec![damage(1, false)], edit(1))),
        ),
        both(
            "a line of the page is damaged, each reads as deleted, both sides edit",
            {
                then(after(
                    vec![damage(1, true), holon(HolonOp::Edit, 0)],
                    edit(1),
                ))
            },
        ),
        both(
            "a line of the page is damaged, each reads as deleted, the user edits, then a stop",
            then(after(
                vec![damage(1, true)],
                after(edit(1), vec![crash.clone()]),
            )),
        ),
        both(
            "a line of the page is damaged before the first take-in",
            vec![Action::AtOnce, damage(2, true)]
                .into_iter()
                .chain(then(edit(0)))
                .collect(),
        ),
        both(
            "a line of the page is damaged while its write is open, then a stop",
            then(vec![
                holon(HolonOp::Edit, 0),
                Action::RunUntil(Kind::Change),
                damage(1, true),
                crash,
            ]),
        ),
        both(
            "a line of the page is damaged, then a program saves late into a slot",
            after(
                slot_open(),
                then(vec![
                    damage(1, true),
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    TO_THE_LOOK,
                ]),
            ),
        ),
        both(
            "a page is emptied, a line of it is damaged, and the user answers",
            then(vec![
                open(0),
                Action::Extra(Extra::Blank { buffer: 0 }),
                save(0),
                Action::Settle,
                damage(1, true),
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
            ]),
        ),
    ]
}

/// A call fails, then the folder of the vault goes, then it comes back
///.
fn vault_gone() -> Vec<Example> {
    let fails = |kind| Action::ReleaseKind {
        kind,
        fault: Fault::Before,
    };
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let hangs = |kind| Action::ReleaseKind {
        kind,
        fault: Fault::Hang,
    };
    let gone = || {
        vec![
            Action::FolderGone,
            pass(310_000),
            Action::Extra(Extra::OnlyVaultNotThere),
        ]
    };
    let back = |mut first: Vec<Action>| {
        first.extend(gone());
        first.extend([Action::Rest, Action::Rest]);
        first
    };
    let late_edit = || {
        after(
            slot_open(),
            vec![
                typed(0, TextOp::Edit, 1),
                late(0),
                TO_THE_LOOK,
                fails(Kind::LookAtSlot),
            ],
        )
    };
    let back_until = |first: Vec<Action>, kind| {
        let then = [
            Action::Extra(Extra::FolderBack),
            Action::RunUntil(kind),
            Action::Extra(Extra::NoFailureTold),
            Action::Rest,
        ];
        after(after(first, gone()), then.to_vec())
    };
    vec![
        (
            "the folder of the vault goes before the first write of a page",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::FolderGone,
                pass(1_000),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                pass(6_000),
                Action::Extra(Extra::Lines(2)),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        // The read of the write sees it first, no listing does.
        (
            "the folder of the vault goes while the first write of a page reads its file",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Read),
                Action::FolderGone,
                release(Kind::Read),
                pass(1_000),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                pass(6_000),
                Action::Extra(Extra::Lines(2)),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        // `FileEnd` does not say that the folder is gone; the next try sees it.
        (
            "the folder of the vault goes before the exchange of the first write of a page",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Change),
                Action::FolderGone,
                release(Kind::Change),
                pass(6_000),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                pass(6_000),
                Action::Extra(Extra::Lines(2)),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        // Until the next try ends, nothing tells the failure from before.
        (
            "the first write of a page fails, the folder goes and comes back, and the next try runs",
            Start::PageOnly,
            back_until(vec![Action::AtOnce, fails(Kind::Change)], Kind::Change),
            Want::Nothing,
        ),
        both(
            "a take-in fails, the folder goes and comes back, and the next try runs",
            back_until(
                vec![
                    open(0),
                    typed(0, TextOp::Edit, 0),
                    save(0),
                    fails(Kind::Apply),
                ],
                Kind::Apply,
            ),
        ),
        both(
            "a look at a slot fails, the folder goes and comes back, and the next look runs",
            back_until(late_edit(), Kind::LookAtSlot),
        ),
        (
            "the first write of a page fails, then the folder of the vault goes",
            Start::PageOnly,
            back(vec![Action::AtOnce, fails(Kind::Change)]),
            Want::Nothing,
        ),
        both(
            "a take-in fails, then the folder of the vault goes",
            back(vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                fails(Kind::Apply),
            ]),
        ),
        both(
            "a look at a slot fails, then the folder of the vault goes",
            back(late_edit()),
        ),
        both(
            "two saves of the records never end, and the folder of the vault goes and comes back",
            after(
                vec![
                    Action::Rest,
                    holon(HolonOp::Edit, 0),
                    Action::RunUntil(Kind::Change),
                    Action::ReleaseKind {
                        kind: Kind::Change,
                        fault: Fault::None,
                    },
                    hangs(Kind::SaveRecords),
                    Action::Extra(Extra::Slow {
                        calls: &[(Kind::SaveRecords, 900_000)],
                        ms: 45_000,
                        most: 0,
                    }),
                    hangs(Kind::SaveRecords),
                    pass(170_000),
                    Action::Extra(Extra::ToldNotSaved),
                ],
                after(
                    gone(),
                    vec![
                        Action::Extra(Extra::FolderBack),
                        pass(310_000),
                        Action::Extra(Extra::ToldNotSaved),
                        Action::Rest,
                    ],
                ),
            ),
        ),
        both(
            "the folder of the vault is gone, then it is there and no listing can read it",
            after(
                after(vec![Action::Rest], gone()),
                vec![
                    Action::Extra(Extra::FolderBack),
                    Action::ReleaseKind {
                        kind: Kind::List,
                        fault: Fault::Never,
                    },
                    Action::Extra(Extra::OnlyCannotRead),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a look at a slot fails before and after the folder of the vault was gone",
            after(
                late_edit(),
                after(
                    gone(),
                    vec![
                        Action::Extra(Extra::FolderBack),
                        fails(Kind::LookAtSlot),
                        Action::Extra(Extra::ToldCannotRead),
                        Action::Rest,
                    ],
                ),
            ),
        ),
        both(
            "a removal of a slot fails, then the folder of the vault goes",
            back(after(
                slot_open(),
                vec![Action::Advance { ms: 600_100 }, fails(Kind::RemoveSlot)],
            )),
        ),
    ]
}

fn stops_before_the_exchange() -> Vec<Example> {
    let copy = |n: &holon_file_sync::notice::Notice| matches!(n.what, What::KeptCopy { .. });
    let looks = [
        (
            "a stop before the exchange, another line is edited, the first look fails",
            Fault::Before,
        ),
        (
            "a stop before the exchange, another line is edited, the first look hangs",
            Fault::Hang,
        ),
        (
            "a stop before the exchange, another line is edited, a good first look",
            Fault::None,
        ),
    ];
    let steps = |fault| {
        vec![
            open(0),
            holon(HolonOp::Edit, 0),
            Action::RunUntil(Kind::Change),
            CRASH,
            typed(0, TextOp::Edit, 1),
            save(0),
            Action::Extra(Extra::Look(fault)),
            Action::Rest,
            Action::Extra(Extra::Lines(3)),
        ]
    };
    looks
        .map(|(name, fault)| (name, Start::Both, steps(fault), Want::Has("KeptCopy", copy)))
        .to_vec()
}

/// A disk without the exchange: a program saves in place into the new, empty
/// file after Holon looked at it, so the page has the text of the program and
/// behind it the one of Holon. Or the process ends before Holon reads that.
fn saves_under_the_append() -> Vec<Example> {
    let step = || Action::Release {
        at: 0,
        fault: Fault::None,
    };
    let case = |name, op, at, stops: bool| {
        let mut steps = vec![
            open(0),
            typed(0, op, at),
            Action::Extra(Extra::PartBytes(0)),
            holon(HolonOp::Edit, 0),
            Action::RunUntil(Kind::Change),
            step(),
            step(),
            save(0),
            Action::Odd(super::case::Odd::PageOpen),
            step(),
        ];
        steps.extend(stops.then_some(CRASH));
        steps.push(Action::Rest);
        (name, Start::Both, steps, Want::Nothing)
    };
    vec![
        case(
            "a save of another line under the append",
            TextOp::Edit,
            1,
            false,
        ),
        case(
            "a save of the same line under the append",
            TextOp::Edit,
            0,
            false,
        ),
        case(
            "a save of a new line under the append",
            TextOp::Add,
            1,
            false,
        ),
        case(
            "a save of another line under the append, and a stop",
            TextOp::Edit,
            1,
            true,
        ),
        case(
            "a save of the same line under the append, and a stop",
            TextOp::Edit,
            0,
            true,
        ),
        case(
            "a save of a new line under the append, and a stop",
            TextOp::Add,
            1,
            true,
        ),
    ]
}

/// A take-in landed in the store, and the process ends before its record.
fn stop_before_the_record() -> Vec<Action> {
    vec![
        open(0),
        typed(0, TextOp::Edit, 0),
        save(0),
        release(Kind::Apply),
        Action::RunUntil(Kind::SaveRecords),
        CRASH,
    ]
}

/// A write on a disk without an exchange of names stops in the middle.
fn stop_in_a_part(line: usize, behind: &'static str) -> Vec<Action> {
    let step = || Action::Release {
        at: 0,
        fault: Fault::None,
    };
    vec![
        Action::Extra(Extra::PartEnds { line, behind }),
        holon(HolonOp::Edit, 0),
        Action::RunUntil(Kind::Change),
        step(),
        step(),
        CRASH,
        Action::Rest,
        Action::Extra(Extra::Lines(3)),
    ]
}

/// Program 2 saves an old text while a take-in of another text has no saved
/// record. When its end is known, the record comes first and the old text is an
/// edit like each other.
fn saves_after_a_take_in_that_ended_late() -> Vec<Example> {
    let fails = |kind, fault| Action::ReleaseKind { kind, fault };
    let case = |name, end: Vec<Action>, w4| {
        let first = vec![
            holon(HolonOp::Edit, 0),
            open(2),
            holon(HolonOp::Edit, 7),
            fails(Kind::LookAtSlot, Fault::Before),
            open(0),
            holon(HolonOp::EditBad, 3),
            Action::Rest,
            save(0),
        ];
        // The file showed each word of Holon before an older window saved
        // (#2082). Program 0 saved w4 again, and Holon takes it as a word of
        // that program while the take-in has no good end.
        let over = |word, why| Action::Extra(Extra::Excused(word, Some(why)));
        let last = vec![
            save(2),
            Action::Rest,
            over("w4", w4),
            over("w5", Why::OldBuffer),
            over("w7", Why::OldBuffer),
        ];
        (
            name,
            Start::FileOnly,
            after(after(first, end), last),
            Want::Nothing,
        )
    };
    vec![
        case(
            "the store is not saved after a take-in, and another program saves an old text",
            vec![fails(Kind::Save, Fault::Before)],
            Why::OtherEditor,
        ),
        case(
            "the record is not saved after a take-in, and another program saves an old text",
            vec![
                Action::RunUntil(Kind::Save),
                release(Kind::Save),
                fails(Kind::SaveRecords, Fault::Before),
            ],
            Why::OldBuffer,
        ),
        case(
            "nobody knows the end of a take-in, and another program saves an old text",
            vec![fails(Kind::Apply, Fault::After)],
            Why::OtherEditor,
        ),
    ]
}

/// Program 2 saves between the slot row and the exchange, so the file comes off
/// with a text that the row does not have. Then program 0 saves into the slot.
fn old_text_of_the_row_in_the_slot() -> Vec<Example> {
    let case = |name, types: Option<Action>| {
        let mut steps = vec![
            open(2),
            holon(HolonOp::EditBold, 3),
            Action::ReleaseKind {
                kind: Kind::LookAtSlot,
                fault: Fault::Before,
            },
            open(0),
            holon(HolonOp::Edit, 3),
            Action::RunUntil(Kind::Change),
            save(2),
            Action::Rest,
        ];
        steps.extend(types);
        steps.extend([late(0), holon(HolonOp::Edit, 0), Action::Rest]);
        (name, Start::FileOnly, steps, Want::Nothing)
    };
    vec![
        case("the old text of the row is saved into its slot", None),
        case(
            "the old text of the row is saved into its slot, with an edit of its first line",
            Some(typed(0, TextOp::Append, 0)),
        ),
        case(
            "the old text of the row is saved into its slot, with an edit of its second line",
            Some(typed(0, TextOp::Append, 1)),
        ),
    ]
}

/// The process ends when the first `bytes` of a text of Holon are on the disk.
pub fn stops_at_each_byte() -> Vec<(String, Start, Vec<Action>, Want)> {
    let letter = || Action::Extra(Extra::Letter { at: 0 });
    let part = |bytes| Action::Extra(Extra::PartBytes(bytes));
    let change = || release(Kind::Change);
    let end = |lines| [CRASH, Action::Rest, Action::Extra(Extra::Lines(lines))];
    let page = (0..=97).map(|bytes| {
        let mut steps = vec![part(bytes), letter(), change(), change()];
        steps.extend(end(3));
        (
            format!("a stop at byte {bytes} of a page"),
            Start::Both,
            steps,
        )
    });
    let new = (0..=50).map(|bytes| {
        let mut steps = vec![Action::AtOnce, part(bytes), letter(), change(), change()];
        steps.extend(end(2));
        (
            format!("a stop at byte {bytes} of a new file"),
            Start::PageOnly,
            steps,
        )
    });
    page.chain(new)
        .map(|(name, start, steps)| (name, start, steps, Want::Nothing))
        .collect()
}

/// A copy of a line without its id makes the take-in ask the store a second
/// time: the first id that it would get is the one of the line.
fn between_the_views(op: TextOp, edit: HolonOp) -> Vec<Action> {
    vec![
        open(0),
        typed(0, op, 0),
        typed(0, TextOp::Retype, 2),
        save(0),
        release(Kind::View),
        holon(edit, 0),
        Action::Rest,
    ]
}

/// The user empties the page, Holon edits it, and an answer comes on the
/// question from before that edit.
fn only_a_late_answer(pick: usize) -> Vec<Action> {
    vec![
        open(0),
        typed(0, TextOp::Delete, 0),
        typed(0, TextOp::Delete, 0),
        save(0),
        Action::Settle,
        holon(HolonOp::Edit, 0),
        Action::Settle,
        Action::Extra(Extra::LateAnswer { pick }),
        Action::Rest,
    ]
}

/// The store cannot be saved, and the process ends: the next start finds the
/// store from before the take-in.
fn store_not_saved() -> Vec<Example> {
    use Action::*;
    let not_saved = || ReleaseKind {
        kind: Kind::Save,
        fault: Fault::Before,
    };
    // The next try comes after 5 s.
    let a_second = || Extra(self::Extra::Pass { ms: 1_000 });
    let slot_text = || {
        after(
            slot_open(),
            vec![typed(0, TextOp::Edit, 1), late(0), TO_THE_LOOK],
        )
    };
    let mut eleven_minutes = slot_text();
    eleven_minutes.extend((0..132).map(|_| not_saved()));
    eleven_minutes.extend([a_second(), CRASH, Rest]);
    vec![
        both(
            "the store cannot be saved after a take-in, then a stop",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                not_saved(),
                a_second(),
                CRASH,
                Rest,
            ],
        ),
        both(
            "the store cannot be saved after the text of a slot, then a stop",
            after(slot_text(), vec![not_saved(), a_second(), CRASH, Rest]),
        ),
        both(
            "the store cannot be saved for 11 minutes after the text of a slot, then a stop",
            eleven_minutes,
        ),
    ]
}

/// A start on a store from before the last changes.
fn older_stores() -> Vec<Example> {
    use Action::*;
    let older = || Crash { back: 1 };
    vec![
        both(
            "Holon adds a line, then a start on the store from before it",
            vec![holon(HolonOp::AddAfter, 0), Rest, older(), Rest],
        ),
        both(
            "Holon edits a line, then a start on the store from before it",
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                holon(HolonOp::Edit, 0),
                Rest,
                older(),
                Rest,
            ],
        ),
        both(
            "a stop after an edit in the file, then a start on the store from before an edit in Holon",
            vec![
                holon(HolonOp::Edit, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                older(),
                Rest,
            ],
        ),
        both(
            "a stop after the exchange of a new line, then a start on the store from before it",
            vec![
                holon(HolonOp::AddAfter, 0),
                release(Kind::Change),
                RunUntil(Kind::SaveRecords),
                older(),
                Rest,
            ],
        ),
        both(
            "a stop before the exchange, then a start on the store from before the edit",
            vec![
                holon(HolonOp::Edit, 0),
                RunUntil(Kind::Change),
                older(),
                Rest,
            ],
        ),
        both(
            "a stop right after the exchange",
            vec![
                holon(HolonOp::Edit, 0),
                release(Kind::Change),
                RunUntil(Kind::LookAtSlot),
                CRASH,
                Rest,
            ],
        ),
        both(
            "Holon adds a line, an old buffer is saved while the page is off its path",
            vec![
                open(0),
                typed(0, TextOp::Append, 1),
                holon(HolonOp::AddAfter, 0),
                release(Kind::Change),
                save(0),
                Rest,
            ],
        ),
        both(
            "a stop while the page is off its path",
            vec![holon(HolonOp::Edit, 0), release(Kind::Change), CRASH, Rest],
        ),
        both(
            "a program saves a cut page, then a start on the store from before a deletion, and the page is saved whole",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                Rest,
                open(0),
                CutSlots,
                save(0),
                older(),
                Rest,
            ],
        ),
        both(
            "a program edits a line and saves a cut page, then a start on the store from before a deletion, and the page is saved whole",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 0),
                CutSlots,
                save(0),
                older(),
                Rest,
            ],
        ),
        both(
            "a program saves a cut page, then a start on the same store, and the page is saved whole",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                Rest,
                open(0),
                CutSlots,
                save(0),
                CRASH,
                Rest,
            ],
        ),
        both(
            "a program edits a line and saves a cut page, then a start on the same store, and the page is saved whole",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 0),
                CutSlots,
                save(0),
                CRASH,
                Rest,
            ],
        ),
        both(
            "a start on the store from before a deletion, and after the first take-in a program deletes the line in a cut page that is saved whole",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Edit, 0),
                Rest,
                older(),
                Settle,
                open(0),
                typed(0, TextOp::Delete, 0),
                CutSlots,
                save(0),
                Rest,
            ],
        ),
    ]
}

/// The store of the last start has the third line, the record has it not, and
/// buffer 2 holds the page without it.
fn third_line_only_in_the_store() -> Vec<Action> {
    use Action::*;
    vec![holon(HolonOp::Delete, 2), Rest, open(2), Crash { back: 1 }]
}

fn older_lines_and_the_base() -> Vec<Example> {
    use Action::*;
    vec![
        both(
            "a program saves the page before the line of an older store was in it",
            after(
                third_line_only_in_the_store(),
                vec![save(2), Rest, Extra(self::Extra::Lines(3))],
            ),
        ),
        both(
            "the page got the line of an older store at a rest without a take-in, then a program saves without it",
            after(
                third_line_only_in_the_store(),
                vec![
                    typed(2, TextOp::Garble, 0),
                    save(2),
                    Rest,
                    Undo { buffer: 2 },
                    save(2),
                    Rest,
                    Extra(self::Extra::Lines(2)),
                ],
            ),
        ),
    ]
}

fn first_take_ins_at_their_limit() -> Vec<Example> {
    use Action::*;
    let base = |yes| Extra(self::Extra::BaseTaken(yes));
    let past = Advance { ms: 600_100 };
    let case = |name, start, steps| (name, start, after(vec![AtOnce], steps), Want::Nothing);
    vec![
        case(
            "the first take-in passes its limit before its Apply, then Holon edits",
            Start::NotesLost,
            vec![
                RunUntil(Kind::View),
                past.clone(),
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                base(false),
                holon(HolonOp::SetShown, 0),
                DamageRows(0),
            ],
        ),
        case(
            "the first take-in passes its limit after an Apply that changed nothing",
            Start::NotesLost,
            vec![
                RunUntil(Kind::Apply),
                holon(HolonOp::Delete, 0),
                release(Kind::Apply),
                RunUntil(Kind::View),
                past.clone(),
                release(Kind::View),
                base(false),
                Rest,
            ],
        ),
        case(
            "the first take-in lands in its time, then Holon edits",
            Start::NotesLost,
            vec![
                RunUntil(Kind::View),
                Settle,
                base(true),
                holon(HolonOp::SetShown, 0),
                Rest,
            ],
        ),
        case(
            "the first take-in passes its limit after its Apply, then Holon edits",
            Start::NotesLost,
            vec![
                release(Kind::Apply),
                RunUntil(Kind::SaveRecords),
                past,
                base(true),
                holon(HolonOp::SetShown, 0),
                Rest,
            ],
        ),
        case(
            "the first take-in needs no Apply and ends in its time",
            Start::BaseNotKnown,
            vec![Settle, base(true), holon(HolonOp::SetShown, 0), Rest],
        ),
    ]
}

fn stops_in_a_take_in() -> Vec<Example> {
    use Action::*;
    let emptied = |pick| {
        vec![
            open(0),
            typed(0, TextOp::Delete, 0),
            typed(0, TextOp::Delete, 0),
            save(0),
            Settle,
            Answer {
                at: 0,
                pick,
                agent: false,
                old: false,
            },
        ]
    };
    vec![
        both(
            "a stop before the record of a deletion, then the user takes the deletion back",
            vec![
                open(0),
                typed(0, TextOp::Delete, 1),
                save(0),
                release(Kind::Apply),
                RunUntil(Kind::SaveRecords),
                CRASH,
                Undo { buffer: 0 },
                save(0),
                Rest,
            ],
        ),
        both(
            "an accepted removal lands and its end is not known",
            after(
                emptied(0),
                vec![
                    ReleaseKind {
                        kind: Kind::Apply,
                        fault: Fault::After,
                    },
                    Settle,
                    Extra(self::Extra::NoQuestion),
                    Rest,
                ],
            ),
        ),
        both(
            "Holon repairs the line because of which a take-in was refused",
            vec![
                open(0),
                holon(HolonOp::EditBad, 0),
                typed(0, TextOp::Edit, 1),
                save(0),
                Settle,
                holon(HolonOp::Edit, 0),
                Rest,
            ],
        ),
    ]
}

fn pair(buffer: usize, op: TextOp, at: usize, other: usize) -> Action {
    Action::Type {
        buffer,
        op,
        at,
        other,
    }
}

const LIST_FAILS: Action = Action::ReleaseKind {
    kind: Kind::List,
    fault: Fault::Before,
};

/// An Apply without a known end, beside texts of slots and lines that go.
fn known_by_a_slot_or_a_note() -> Vec<Example> {
    let fails = |kind, fault| Action::ReleaseKind { kind, fault };
    let two_page_saves = || {
        vec![
            save(1),
            fails(Kind::Apply, Fault::After),
            save(0),
            Action::Rest,
        ]
    };
    // The file showed w9 of Holon before the older window 1 saved (#2082).
    let over_w9 = || {
        let mut steps = two_page_saves();
        steps.push(Action::Extra(Extra::Excused("w9", Some(Why::OldBuffer))));
        steps
    };
    let add = || vec![holon(HolonOp::AddAfter, 0), Action::Rest];
    let pass = |ms| Action::Extra(Extra::Pass { ms });
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    // The old programs type into the first line while the page is damaged:
    // program 0 gets w8 over w6, program 1 gets w7.
    let typed_beside = |slots: [bool; 2]| {
        let mut steps = after(two_slots(), vec![Action::Rest, damage()]);
        for buffer in [0, 1, 0] {
            steps.push(typed(buffer, TextOp::Edit, 0));
            if slots[buffer] {
                steps.extend([late(buffer), pass(2_000)]);
            }
        }
        steps.push(damage());
        steps
    };
    // w7 goes without a copy: an older window of the same side saved over it
    // (OLDWINDOWOVERPERSON1987).
    let w8_alone = || vec![newest("w8")];
    let stands = |word, copy| vec![newest(word), Action::Extra(Extra::WordKept(copy))];
    vec![
        both(
            "the page takes a line without its id away with a hidden value of Holon, and a slot brings the line back",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 0)),
                vec![save(0), holon(HolonOp::SetHidden, 2), Action::Rest],
            ),
        ),
        both(
            "a program saves the same text again into a slot that was read, but not taken in",
            after(
                first_slot_saved_last(1, 310_000),
                vec![fails(Kind::Apply, Fault::Before), late(1), Action::Rest],
            ),
        ),
        both(
            "a take-in without a known end, then another save, and the first text stands also in a slot",
            after(
                after(first_slot_saved_last(0, 0), add()),
                after(two_page_saves(), stands("w8", "w7")),
            ),
        ),
        both(
            "a take-in without a known end, then another save, and the slot with the first text is gone",
            after(
                after(first_slot_saved_last(0, 0), add()),
                after(
                    after(vec![pass(700_000), Action::Rest], over_w9()),
                    stands("w8", "w7"),
                ),
            ),
        ),
        both(
            "a take-in without a known end, then another save, and no slot has a new text",
            after(
                after(typed_beside([false, false]), add()),
                after(over_w9(), w8_alone()),
            ),
        ),
        both(
            "a take-in without a known end, then another save, and the only slot, with the first text, is free again",
            after(
                after(typed_beside([false, true]), add()),
                after(over_w9(), stands("w8", "w7")),
            ),
        ),
        both(
            "a take-in without a known end, then another save, and the core did not read the slot with the first text yet",
            after(
                two_slots(),
                after(
                    vec![
                        Action::Rest,
                        damage(),
                        typed(0, TextOp::Edit, 0),
                        typed(1, TextOp::Edit, 0),
                        late(1),
                        typed(0, TextOp::Edit, 0),
                        damage(),
                    ],
                    after(two_page_saves(), stands("w8", "w7")),
                ),
            ),
        ),
        both(
            "a take-in without a known end, then another save, and only the other text went into a slot",
            after(
                after(typed_beside([true, false]), add()),
                after(over_w9(), w8_alone()),
            ),
        ),
        both(
            "the first text went into a slot that is free again, the other one into the page, then a take-in without a known end and another save",
            after(
                after(typed_beside([false, true]), vec![save(0)]),
                after(add(), after(over_w9(), stands("w8", "w7"))),
            ),
        ),
        (
            "a slot gets a line without its task, and Holon deleted this line",
            Start::FileOnly,
            vec![
                open(1),
                holon(HolonOp::SetTask, 0),
                Action::RunUntil(Kind::LookAtSlot),
                open(0),
                holon(HolonOp::Delete, 3),
                save(1),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::Rest,
                late(1),
                Action::Rest,
            ],
            Want::Has("Overruled(Life)", |n| {
                n.what == What::Overruled(Overruled::Life)
            }),
        ),
        both(
            "a take-in fails, the next one notes its new line, and Holon deletes this line",
            vec![
                Action::AtOnce,
                fails(Kind::SaveRecords, Fault::Late),
                Action::EndLate { at: 0 },
                Action::Release {
                    at: 0,
                    fault: Fault::Before,
                },
                Action::Maybe(&LIST_FAILS),
                holon(HolonOp::Delete, 2),
                Action::Rest,
            ],
        ),
    ]
}

/// An old store or an old text comes over what the page and Holon had.
fn old_store_or_old_text() -> Vec<Example> {
    use Action::*;
    let deleted = |name, start, at, back| {
        let steps = vec![
            AtOnce,
            holon(HolonOp::Delete, at),
            ReleaseKind {
                kind: Kind::Change,
                fault: Fault::Before,
            },
            Crash { back },
            Rest,
        ];
        (name, start, steps, Want::Nothing)
    };
    let append = || typed(0, TextOp::Append, 2);
    let done = || Release {
        at: 0,
        fault: Fault::None,
    };
    let written = |name, at, back| {
        let steps = vec![
            AtOnce,
            holon(HolonOp::Delete, at),
            holon(HolonOp::Edit, 0),
            Rest,
            Crash { back },
            Rest,
        ];
        (name, Start::Idless, steps, Want::Nothing)
    };
    let no_title = || {
        vec![
            open(1),
            Save {
                buffer: 1,
                how: SaveHow::EmptyThenWrite,
            },
            open(2),
            typed(2, TextOp::Add, 0),
            Save {
                buffer: 2,
                how: SaveHow::Rename,
            },
        ]
    };
    let word_not_taken_in = after(
        after(vec![AtOnce], first_slot_saved_last(2, 0)),
        vec![save(1), save(0), CRASH, Rest],
    );
    let mut over_word = after(vec![AtOnce], first_slot_saved_last(2, 0));
    over_word.extend([
        save(1),
        holon(HolonOp::AddAfter, 0),
        holon(HolonOp::Edit, 1),
        holon(HolonOp::EditBad, 1),
        Settle,
        save(0),
        CRASH,
        Rest,
    ]);
    vec![
        deleted(
            "Holon deletes a line without an id in the page before the first take-in, then a start on the store from before it",
            Start::Idless,
            2,
            2,
        ),
        deleted(
            "Holon deletes a line without an id in the page before the first take-in, then a crash",
            Start::Idless,
            2,
            0,
        ),
        deleted(
            "Holon deletes a line with its id in the page before the first take-in, then a start on the store from before it",
            Start::Idless,
            0,
            2,
        ),
        both(
            "a program saves its word again, then the other one saves the last typed word again beside a new word",
            after(
                first_slot_saved_last(1, 0),
                vec![Settle, late(1), append(), late(0)],
            ),
        ),
        both(
            "a second passes between the two saves of a word again",
            after(
                first_slot_saved_last(1, 0),
                vec![
                    Settle,
                    late(1),
                    Extra(self::Extra::Pass { ms: 1_000 }),
                    append(),
                    late(0),
                ],
            ),
        ),
        both(
            "two programs save their words again without any other change",
            after(first_slot_saved_last(1, 0), vec![Settle, late(1), late(0)]),
        ),
        both(
            "a program saves its older word over a word that the page showed, then that word is saved again",
            after(first_slot_saved_last(1, 0), vec![Settle, save(1), late(0)]),
        ),
        both(
            "a program saves a new word over a word that the page showed, then that word is saved again",
            after(
                first_slot_saved_last(1, 0),
                vec![Settle, typed(1, TextOp::Edit, 1), save(1), late(0)],
            ),
        ),
        (
            "a program saves its older word before Holon read the other one, which is saved again",
            Start::Both,
            after(
                first_slot_saved_last(1, 0),
                vec![
                    save(1),
                    late(0),
                    Rest,
                    newest("w7"),
                    Extra(self::Extra::WordKept("w8")),
                ],
            ),
            Want::Stays("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon edits the line that the page shows, then both programs save it again",
            Start::Both,
            after(
                first_slot_saved_last(1, 0),
                vec![Settle, holon(HolonOp::Edit, 1), save(1), late(0)],
            ),
            Want::Stays("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        both(
            "a program takes its word out of the page again, then the other one saves its older word over it",
            after(
                first_slot_saved_last(1, 0),
                vec![Settle, Undo { buffer: 0 }, save(0), save(1)],
            ),
        ),
        both(
            "the same before Holon read the word",
            after(
                first_slot_saved_last(1, 0),
                vec![Undo { buffer: 0 }, save(0), save(1)],
            ),
        ),
        both(
            "a rest between the save that takes a word out and the next one",
            after(
                first_slot_saved_last(1, 0),
                vec![Settle, Undo { buffer: 0 }, save(0), Rest, save(1)],
            ),
        ),
        both(
            "Holon reads the page between the save that takes a word out and the next one",
            after(
                first_slot_saved_last(1, 0),
                vec![Settle, Undo { buffer: 0 }, save(0), Settle, save(1)],
            ),
        ),
        both(
            "nobody saves a word again after the last typed word",
            after(first_slot_saved_last(1, 0), vec![Settle, append(), late(0)]),
        ),
        both(
            "a program saves its word again over the place of a page that a write took away",
            after(
                first_slot_saved_last(1, 310_000),
                vec![RunUntil(Kind::FreeSlot), done(), done(), done(), save(1)],
            ),
        ),
        written(
            "Holon deletes a line without an id in the page, the page gets it back with a new id, then a start on the store from before it",
            2,
            2,
        ),
        written(
            "Holon deletes a line without an id in the page, the page gets it back with a new id, then a crash",
            2,
            0,
        ),
        written(
            "Holon deletes a line with its id in the page before the first take-in and the page is written, then a start on the store from before it",
            0,
            2,
        ),
        both(
            "a program that never saw the id of a line saves its old text over the word of another program",
            over_word,
        ),
        both(
            "a program that never saw the id of a line saves its old text before Holon has the word of another program",
            word_not_taken_in,
        ),
        (
            "a program saves a line without the title, then Holon types a title",
            Start::FileOnly,
            after(no_title(), vec![Rest, holon(HolonOp::Title, 0), Rest]),
            Want::Nothing,
        ),
        (
            "a program opens the page that another one emptied, and saves a line without the title",
            Start::FileOnly,
            after(no_title(), vec![Rest]),
            Want::Nothing,
        ),
    ]
}

/// The shortest inputs of reds that the random cases found.
fn random_reds() -> Vec<Example> {
    let half = |buffer, how| Action::Save { buffer, how };
    let slots = |at, ms| match at {
        2 => after(vec![Action::AtOnce], first_slot_saved_last(at, ms)),
        _ => first_slot_saved_last(at, ms),
    };
    let late_mark = |delete_at, end: Vec<Action>| {
        let mut steps = vec![
            open(1),
            typed(1, TextOp::Retype, 2),
            Action::Save {
                buffer: 1,
                how: SaveHow::InPlace,
            },
            Action::Settle,
            open(0),
            holon(HolonOp::SetShown, 0),
            typed(0, TextOp::Delete, delete_at),
            Action::ReleaseKind {
                kind: Kind::SaveRecords,
                fault: Fault::Hang,
            },
            Action::Save {
                buffer: 0,
                how: SaveHow::Rename,
            },
        ];
        steps.extend(end);
        steps
    };
    let mut cases = vec![
        (
            "a program deletes a line while the record of a write of Holon ends late",
            Start::Both,
            late_mark(3, vec![]),
            Want::Nothing,
        ),
        (
            "a program deletes a line while the record of a write of Holon ends late, then a stop",
            Start::Both,
            late_mark(3, vec![Action::Crash { back: 0 }]),
            Want::Nothing,
        ),
        (
            "a program deletes a line while the record of a write of Holon hangs until the process ends",
            Start::Both,
            {
                let mut steps = late_mark(2, vec![]);
                steps.drain(..4);
                steps
            },
            Want::Nothing,
        ),
        (
            "a program deletes the first of two lines with one word, and Holon edits it before the save is read",
            Start::FileOnly,
            vec![
                open(1),
                typed(1, TextOp::Retype, 0),
                save(1),
                Action::Settle,
                typed(1, TextOp::Delete, 0),
                save(1),
                holon(HolonOp::Edit, 0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w1")),
            ],
            Want::Nothing,
        ),
        (
            "a program deletes the second of two lines with one word and takes the id out of the first, and Holon edits the first",
            Start::FileOnly,
            vec![
                open(1),
                typed(1, TextOp::Retype, 0),
                save(1),
                Action::Settle,
                typed(1, TextOp::StripId, 0),
                typed(1, TextOp::Delete, 2),
                save(1),
                holon(HolonOp::Edit, 0),
                Action::Rest,
                Action::Extra(Extra::WordKept("w1")),
                Action::Extra(Extra::WordKept("w7")),
            ],
            Want::Nothing,
        ),
        (
            "two old texts are saved over a new line of Holon with a hidden value, and the first is no outline",
            Start::Both,
            vec![
                Action::Extra(Extra::OnlyOutline),
                open(1),
                typed(1, TextOp::Garble, 0),
                holon(HolonOp::AddAfter, 2),
                holon(HolonOp::SetHidden, 3),
                open(2),
                Action::Rest,
                save(1),
                save(2),
                Action::Rest,
                Action::Extra(Extra::Excused("w6", Some(Why::OldBuffer))),
            ],
            Want::Nothing,
        ),
        (
            "a text that is no outline is saved over a new line of Holon with a hidden value, and the line stays",
            Start::Both,
            vec![
                Action::Extra(Extra::OnlyOutline),
                open(1),
                typed(1, TextOp::Garble, 0),
                holon(HolonOp::AddAfter, 2),
                holon(HolonOp::SetHidden, 3),
                Action::Rest,
                save(1),
                Action::Rest,
                Action::Extra(Extra::Excused("w6", None)),
            ],
            Want::Nothing,
        ),
        (
            "a program types behind a line whose id it took out, and saves into its slot only",
            Start::PageOnly,
            after(
                vec![
                    Action::AtOnce,
                    Action::RunUntil(Kind::Read),
                    Action::Extra(Extra::FileText { cut: false }),
                    release(Kind::Read),
                    Action::Extra(Extra::FileTextGoes),
                    Action::Extra(Extra::Pass { ms: 0 }),
                ],
                vec![
                    open(0),
                    typed(0, TextOp::Paste, 2),
                    typed(0, TextOp::StripId, 4),
                    holon(HolonOp::SetTask, 0),
                    typed(0, TextOp::Append, 1),
                    Action::Stop,
                    late(0),
                    Action::Rest,
                ],
            ),
            Want::Nothing,
        ),
        (
            "a program takes away a line that another one shows without its id and edits in a slot",
            Start::FileOnly,
            vec![
                open(0),
                open(2),
                typed(2, TextOp::Add, 0),
                save(2),
                Action::Rest,
                typed(2, TextOp::Edit, 0),
                save(0),
                late(2),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a program types behind its word in a line without its id, beside a slot with the id",
            after(
                slots(2, 0),
                vec![typed(0, TextOp::Append, 2), save(0), Action::Rest],
            ),
        ),
        both(
            "a program empties the page, and the text of another one with the word of its slot goes over it",
            after(
                slots(1, 0),
                vec![
                    half(1, SaveHow::EmptyThenWrite),
                    half(0, SaveHow::Rename),
                    Action::Rest,
                    newest("w8"),
                ],
            ),
        ),
        both(
            "a program empties the page, and a text from before a new line of Holon goes over it",
            vec![
                holon(HolonOp::AddAfter, 0),
                open(2),
                Action::Settle,
                open(1),
                half(1, SaveHow::EmptyThenWrite),
                half(2, SaveHow::Rename),
                Action::Rest,
            ],
        ),
        both(
            "a text without the id of a line goes over the page that another program saved",
            after(
                slots(2, 0),
                vec![save(1), save(0), Action::Rest, newest("w8")],
            ),
        ),
        both(
            "a page brings the word of the older one of two slots",
            after(slots(2, 310_000), vec![save(1), Action::Rest, newest("w8")]),
        ),
        both(
            "the later slot text goes into a copy beside a refused text of Holon",
            after(
                slots(1, 0),
                vec![
                    holon(HolonOp::EditBad, 2),
                    Action::Advance { ms: 600_100 },
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program takes its word back beside the word of another program",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    Action::Undo { buffer: 1 },
                    late(1),
                    Action::Rest,
                    newest("w8"),
                ],
            ),
        ),
        (
            "an older store, then the save of a program that never read a value of Holon",
            Start::FileOnly,
            vec![
                open(0),
                holon(HolonOp::SetShown, 0),
                Action::Settle,
                holon(HolonOp::Edit, 0),
                Action::Settle,
                holon(HolonOp::Edit, 0),
                Action::Rest,
                Action::Crash { back: 1 },
                save(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program types over its word between the two halves of its save",
            Start::FileOnly,
            vec![
                open(2),
                typed(2, TextOp::Edit, 0),
                half(2, SaveHow::EmptyThenWrite),
                typed(2, TextOp::Edit, 0),
                late(2),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program takes its word back between the two halves of its save",
            Start::FileOnly,
            vec![
                holon(HolonOp::Edit, 0),
                open(2),
                Action::Settle,
                typed(2, TextOp::Paste, 0),
                half(2, SaveHow::DeleteCreate),
                Action::Undo { buffer: 2 },
                late(2),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "the folder goes during the first take-in, then an edit in Holon",
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::SaveRecords),
                Action::FolderGone,
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                holon(HolonOp::SetTask, 0),
                Action::Rest,
            ],
        ),
        (
            "an edit beside a write into a page that a program has open, then a stop",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 0),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the core hears of the edit before the stop",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 0),
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the write ends before the stop",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::RunUntil(Kind::Change),
                holon(HolonOp::Edit, 0),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the edit comes after the write",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::RunUntil(Kind::Change),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 0),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same with two edits",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same with an edit of another line",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 1),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "the same, and the change of the file is open at the edit and the stop",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::RunUntil(Kind::Change),
                holon(HolonOp::Edit, 0),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a write into a page that a program has open, a rest, an edit, then a stop",
            Start::FileOnly,
            vec![
                Action::Holon {
                    op: HolonOp::Move,
                    at: 0,
                    other: 2,
                },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Odd(super::case::Odd::PageOpen),
                Action::RunUntil(Kind::Change),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::None,
                },
                Action::Rest,
                holon(HolonOp::Edit, 0),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line after the Apply of the first take-in failed",
            Start::NotesLost,
            vec![
                Action::AtOnce,
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                holon(HolonOp::Delete, 0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a file is cut and broken after its first read, before any record of it",
            vec![
                Action::AtOnce,
                Action::Odd(super::case::Odd::PartUnreadable),
                holon(HolonOp::Edit, 0),
                open(2),
                holon(HolonOp::Edit, 0),
                Action::CutSlots,
                typed(2, TextOp::Garble, 0),
                Action::Extra(Extra::Pass { ms: 0 }),
                save(2),
                Action::Rest,
            ],
        ),
        (
            "Holon and a program change one line, then the program saves an id two times",
            Start::PageOnly,
            vec![
                open(1),
                typed(1, TextOp::Edit, 1),
                holon(HolonOp::Edit, 1),
                Action::Rest,
                typed(1, TextOp::Paste, 0),
                late(1),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon sets the title two times, then an old buffer goes over the page",
            Start::FileOnly,
            vec![
                holon(HolonOp::Title, 0),
                Action::RunUntil(Kind::LookAtSlot),
                holon(HolonOp::Title, 0),
                open(2),
                holon(HolonOp::Edit, 0),
                Action::Rest,
                save(2),
                Action::Rest,
                Action::Extra(Extra::NoNotice),
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a line, the first write landed and its end hangs",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::WatchLost,
                Action::RunUntil(Kind::FreeSlot),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::Hang,
                },
                holon(HolonOp::Delete, 0),
                Action::DamageRows(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon types a refused text, the first write landed and its end hangs",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Hang,
                },
                holon(HolonOp::EditBad, 0),
                Action::DamageRows(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a program types a line between the header lines, then Holon writes the page",
            vec![
                open(0),
                Action::Extra(Extra::Replace {
                    buffer: 0,
                    old: "#+TITLE: page\n",
                    new: "#+DESCRIPTION: d\n",
                }),
                save(0),
                Action::Settle,
                holon(HolonOp::Title, 0),
                Action::Rest,
                open(0),
                Action::Extra(Extra::Replace {
                    buffer: 0,
                    old: "#+DESCRIPTION: d\n",
                    new: "#+DESCRIPTION: d\nbetween the header lines\n",
                }),
                save(0),
                Action::Rest,
                holon(HolonOp::Edit, 0),
                Action::Rest,
                Action::Extra(Extra::FileHas("#+DESCRIPTION: d\n")),
            ],
        ),
        both(
            "a late write types over a word that the first half of another save took out",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Action::Rest,
                open(1),
                open(2),
                typed(1, TextOp::Edit, 0),
                Action::Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                late(1),
                Action::Rest,
            ],
        ),
        both(
            "a stop in a take-in, then two half saves whose second halves come in the other order",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    Action::Rest,
                    Action::Save {
                        buffer: 1,
                        how: SaveHow::EmptyThenWrite,
                    },
                    Action::ReleaseKind {
                        kind: Kind::View,
                        fault: Fault::Hang,
                    },
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::EmptyThenWrite,
                    },
                    Action::Rest,
                    Action::Extra(Extra::WordKept("w8")),
                ],
            ),
        ),
        both(
            "a program pastes a copy of a line and types a word behind its text",
            vec![
                open(0),
                typed(0, TextOp::PasteMore, 0),
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "two programs save a line into the page, and the first one shows it without its id",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(2, 0),
                    vec![
                        save(0),
                        save(1),
                        Action::Rest,
                        Action::Extra(Extra::WordKept("w8")),
                    ],
                ),
            ),
        ),
        both(
            "a program takes only the id off a line that Holon typed over two times, late",
            after(
                first_slot_saved_last(1, 0),
                vec![
                    Action::ReleaseKind {
                        kind: Kind::Read,
                        fault: Fault::Before,
                    },
                    typed(0, TextOp::StripId, 0),
                    late(0),
                    Action::Rest,
                    Action::Extra(Extra::WordKept("w5")),
                ],
            ),
        ),
        both(
            "a window from before the ids saves over a word that Holon took in, after a stop",
            after(
                [vec![Action::AtOnce], first_slot_saved_last(2, 0)].concat(),
                vec![
                    holon(HolonOp::AddAfter, 0),
                    Action::RunUntil(Kind::Change),
                    save(1),
                    Action::Settle,
                    Action::Stop,
                    Action::ReleaseKind {
                        kind: Kind::Read,
                        fault: Fault::Before,
                    },
                    save(0),
                    Action::Rest,
                    Action::Extra(Extra::WordKept("w8")),
                ],
            ),
        ),
        both(
            "Holon types over the word of a line without its id, which came in with a new line",
            after(
                [vec![Action::AtOnce], first_slot_saved_last(2, 0)].concat(),
                vec![
                    typed(0, TextOp::Edit, 2),
                    save(0),
                    Action::Settle,
                    holon(HolonOp::Delete, 0),
                    holon(HolonOp::Edit, 0),
                    Action::Rest,
                    Action::Extra(Extra::WordKept("w11")),
                ],
            ),
        ),
        both(
            "a program opens the page after Holon typed over the word of a line without its id, and saves it as it is",
            after(
                [vec![Action::AtOnce], first_slot_saved_last(2, 0)].concat(),
                vec![
                    typed(0, TextOp::Edit, 2),
                    save(0),
                    Action::Settle,
                    holon(HolonOp::Delete, 0),
                    holon(HolonOp::EditBad, 0),
                    open(2),
                    late(2),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a window that never saw the id of a line saves its word again after Holon typed over it",
            after(
                [vec![Action::AtOnce], first_slot_saved_last(2, 0)].concat(),
                vec![
                    typed(0, TextOp::Edit, 2),
                    save(0),
                    Action::Settle,
                    holon(HolonOp::Delete, 0),
                    holon(HolonOp::EditBad, 0),
                    save(0),
                    holon(HolonOp::Edit, 0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "Holon deletes a line again after the note that it came back",
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Apply),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Holon {
                    op: HolonOp::Move,
                    at: 2,
                    other: 2,
                },
                holon(HolonOp::Delete, 1),
                Action::Release {
                    at: 0,
                    fault: Fault::Before,
                },
                Action::Settle,
                holon(HolonOp::Delete, 0),
                Action::Rest,
            ],
        ),
        both(
            "a save is cut in a letter in a slot whose look hangs over a rest",
            vec![
                Action::Rest,
                Action::FolderGone,
                holon(HolonOp::Edit, 0),
                Action::Extra(Extra::Pass { ms: 20_000 }),
                Action::Extra(Extra::OnlyVaultNotThere),
                Action::Extra(Extra::FolderBack),
                Action::Odd(super::case::Odd::PartUnreadable),
                Action::Extra(Extra::Pass { ms: 0 }),
                Action::Rest,
                holon(HolonOp::Edit, 0),
                open(1),
                Action::Stop,
                Action::Release {
                    at: 1,
                    fault: Fault::None,
                },
                holon(HolonOp::SetHidden, 0),
                Action::CutSlots,
                Action::Release {
                    at: 0,
                    fault: Fault::Before,
                },
                late(1),
                Action::ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
                Action::Rest,
            ],
        ),
        (
            "a file is deleted before Holon read the text that a program saved into it",
            Start::FileOnly,
            vec![
                open(1),
                typed(1, TextOp::EditBold, 0),
                holon(HolonOp::MoveUnder, 0),
                Action::ReleaseKind {
                    kind: Kind::FreeSlot,
                    fault: Fault::After,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                save(1),
                Action::DeleteFile,
            ],
            Want::Stays("that the page has no file", gone_with_news),
        ),
        both(
            "a save empties the page, and another program renames a file over it before the second half",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    open(2),
                    Action::Rest,
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::EmptyThenWrite,
                    },
                    Action::Save {
                        buffer: 2,
                        how: SaveHow::Rename,
                    },
                ],
            ),
        ),
        both(
            "a half save goes away under another save, and both texts lack a line that Holon moves",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    holon(HolonOp::AddAfter, 0),
                    Action::Rest,
                    holon(HolonOp::Edit, 0),
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::EmptyThenWrite,
                    },
                    Action::Save {
                        buffer: 1,
                        how: SaveHow::Rename,
                    },
                    holon(HolonOp::MoveUnder, 1),
                    holon(HolonOp::MoveUnder, 2),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a second half goes over a line that came after its program opened the page",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    Action::Rest,
                    open(2),
                    typed(2, TextOp::Add, 0),
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::EmptyThenWrite,
                    },
                    save(2),
                    Action::Extra(Extra::Pass { ms: 2_000 }),
                    Action::Extra(Extra::WordKept("w9")),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a second half without a line that its program had goes over another save",
            vec![
                Action::Rest,
                open(0),
                open(2),
                typed(0, TextOp::Delete, 2),
                typed(2, TextOp::Edit, 0),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                save(2),
                Action::Extra(Extra::Pass { ms: 2_000 }),
                Action::Extra(Extra::WordKept("w5")),
                Action::Rest,
                Action::Extra(Extra::Lines(2)),
            ],
        ),
        both(
            "a second half without a line that its program had goes into the file that came off",
            vec![
                Action::Rest,
                open(0),
                open(2),
                typed(0, TextOp::Delete, 2),
                typed(2, TextOp::Add, 0),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                save(2),
                Action::Extra(Extra::Pass { ms: 2_000 }),
                Action::Extra(Extra::WordKept("w5")),
                Action::Rest,
                Action::Extra(Extra::Lines(4)),
            ],
        ),
        both(
            "a program takes out the line that it typed itself, in two halves",
            vec![
                Action::Rest,
                open(0),
                typed(0, TextOp::Add, 0),
                save(0),
                Action::Rest,
                Action::Extra(Extra::Lines(4)),
                typed(0, TextOp::Delete, 0),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                Action::Rest,
                Action::Extra(Extra::Lines(3)),
            ],
        ),
        both(
            "an old buffer saves over a word that came from a slot, whose line had no id there",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(2, 310_000),
                    vec![Action::Settle, save(1), Action::Rest],
                ),
            ),
        ),
        both(
            "an old buffer saves the page while such a word stands only in its slot",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(2, 0),
                    vec![save(1), Action::Rest, Action::Extra(Extra::WordKept("w8"))],
                ),
            ),
        ),
        both(
            "an old buffer saves the page while such a word stands only in the store",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(2, 310_000),
                    vec![
                        Action::RunUntil(Kind::Change),
                        save(1),
                        Action::Rest,
                        Action::Extra(Extra::WordKept("w8")),
                    ],
                ),
            ),
        ),
        both(
            "Holon types into a new line whose first Apply had no known end",
            vec![
                Action::AtOnce,
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                Action::Extra(Extra::Pass { ms: 6_000 }),
                Action::Extra(Extra::WordKept("w3")),
                holon(HolonOp::EditBad, 2),
                Action::Rest,
            ],
        ),
        (
            "a line with the name of a typed field goes, and the line below it stands too deep",
            Start::FileOnly,
            vec![
                Action::AtOnce,
                open(0),
                typed(0, TextOp::TypedName, 3),
                save(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a program takes back a word of an unreadable slot text whose copy failed",
            after(
                vec![
                    open(0),
                    holon(HolonOp::Edit, 0),
                    Action::Rest,
                    typed(0, TextOp::Garble, 0),
                    late(0),
                    Action::Advance { ms: 600100 },
                    Action::ReleaseKind {
                        kind: Kind::Keep,
                        fault: Fault::Before,
                    },
                ],
                vec![Action::Undo { buffer: 0 }, late(0), Action::Rest],
            ),
        ),
        both(
            "a program takes back a word of an unreadable slot text that has a copy",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Garble, 0),
                    late(0),
                    Action::Advance { ms: 600100 },
                    Action::Settle,
                    Action::Undo { buffer: 0 },
                    late(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program types a word into a slot and deletes the line, the read between hangs",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Action::Advance { ms: 600100 },
                    Action::ReleaseKind {
                        kind: Kind::ReadSlot,
                        fault: Fault::Hang,
                    },
                    typed(0, TextOp::Delete, 0),
                    late(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program types a word into a slot and deletes the line, the core took the word before",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Action::Advance { ms: 600100 },
                    Action::Settle,
                    typed(0, TextOp::Delete, 0),
                    late(0),
                    Action::Rest,
                    newest("w5"),
                ],
            ),
        ),
        (
            "a stop while the record of the first take-in is saved, after an edit in Holon",
            Start::IdlessNoBase,
            vec![
                Action::AtOnce,
                holon(HolonOp::Edit, 2),
                Action::ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Hang,
                },
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop between the mark of the first take-in and its Apply, after an edit in Holon",
            Start::IdlessNoBase,
            vec![
                Action::AtOnce,
                holon(HolonOp::Edit, 2),
                Action::RunUntil(Kind::Apply),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop after the first take-in was saved, after an edit in Holon",
            Start::IdlessNoBase,
            vec![
                Action::AtOnce,
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                holon(HolonOp::Edit, 2),
                Action::Stop,
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "two slots typed one line, the later one without its id, and the page lacks it",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(2, 0),
                    vec![typed(0, TextOp::MoveUnder, 0), save(0), Action::Rest],
                ),
            ),
        ),
        (
            "a job ends a record that a first write brought late, while the vault was gone",
            Start::PageOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Change),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Late,
                },
                Action::FolderGone,
                Action::Maybe(&Action::ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                }),
                Action::EndLate { at: 0 },
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                holon(HolonOp::SetShown, 0),
                Action::Deliver {
                    at: 0,
                    double: false,
                },
                Action::Release {
                    at: 3,
                    fault: Fault::None,
                },
                Action::Sleep { ms: 1_000 },
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "the later slot text is in a copy beside a refused text, then its program saves the page",
            after(
                first_slot_saved_last(1, 310000),
                vec![holon(HolonOp::EditBad, 2), save(0), Action::Rest],
            ),
        ),
        both(
            "the same after ten minutes, and the rows of the slots are damaged",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    Action::Advance { ms: 600100 },
                    holon(HolonOp::EditBad, 0),
                    save(0),
                    Action::DamageRows(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a slot is saved again after the page",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(1, 0),
                    vec![save(0), late(1), Action::Rest],
                ),
            ),
        ),
        both(
            "a program saves the old line over a word of another one that it never read",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    Action::Undo { buffer: 1 },
                    Action::Settle,
                    Action::Advance { ms: 600100 },
                    save(1),
                    Action::DamageRows(0),
                    Action::Rest,
                ],
            ),
        ),
        (
            "a program empties the page, Holon writes, and the program's old text lands in the slot",
            Start::PageOnly,
            after(
                file_at_a_free_path(false, 0),
                vec![
                    open(0),
                    holon(HolonOp::Edit, 2),
                    Action::Rest,
                    holon(HolonOp::Edit, 1),
                    Action::RunUntil(Kind::Change),
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::EmptyThenWrite,
                    },
                    Action::Extra(Extra::Pass { ms: 0 }),
                    Action::Rest,
                ],
            ),
            Want::Nothing,
        ),
        both(
            "the user deletes the page, and a program saves its old text at the free path",
            after(
                first_slot_saved_last(1, 0),
                vec![
                    Action::RunUntil(Kind::Change),
                    Action::DeleteFile,
                    save(0),
                    Action::Deliver {
                        at: 0,
                        double: false,
                    },
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the user deletes the page before Holon wrote its word, and a program saves its old text there",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Action::RunUntil(Kind::Change),
                Action::DeleteFile,
                save(0),
                Action::Rest,
                newest("w4"),
            ],
        ),
        (
            "an old text goes to the path that a write of Holon left free",
            Start::FileOnly,
            vec![
                open(1),
                holon(HolonOp::Title, 0),
                Action::ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                holon(HolonOp::AddAfter, 0),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Hang,
                },
                save(1),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "the page lacks a line at first, then its program saves it without the id beside a slot",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(2, 0),
                    vec![Action::CutSlots, save(0), save(0), Action::Rest],
                ),
            ),
        ),
        both(
            "an old buffer goes over a new line of Holon after the damage of the page",
            after(
                vec![Action::AtOnce],
                after(
                    first_slot_saved_last(0, 0),
                    vec![
                        holon(HolonOp::AddAfter, 0),
                        holon(HolonOp::SetPart, 3),
                        Action::Rest,
                        save(0),
                        Action::Rest,
                    ],
                ),
            ),
        ),
        both(
            "both sides set the same title",
            vec![
                open(0),
                holon(HolonOp::Title, 0),
                Action::Extra(Extra::SameTitle { buffer: 0 }),
                typed(0, TextOp::Edit, 1),
                save(0),
                Action::Rest,
                Action::Extra(Extra::NoNotice),
            ],
        ),
        both(
            "a program saves a line into its slot, then without its id into the page",
            after(
                first_slot_saved_last(0, 0),
                vec![typed(1, TextOp::StripId, 0), save(1), Action::Rest],
            ),
        ),
        both(
            "the same while Holon can write the page: the later slot text stands",
            after(
                two_slots(),
                vec![
                    Action::Rest,
                    typed(0, TextOp::Edit, 0),
                    late(0),
                    Action::Extra(Extra::Pass { ms: 2_000 }),
                    typed(1, TextOp::Edit, 0),
                    late(1),
                    typed(0, TextOp::Edit, 0),
                    late(0),
                    typed(1, TextOp::StripId, 0),
                    save(1),
                    Action::Rest,
                    newest("w8"),
                ],
            ),
        ),
        both(
            "a program deletes a line with a word that it never read, and its own old slot text brings the line back",
            after(
                first_slot_saved_last(1, 0),
                vec![
                    Action::Settle,
                    typed(1, TextOp::Delete, 0),
                    save(1),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program deletes a line, and a slot holds a word of it that the page never had",
            after(
                two_slots(),
                vec![
                    Action::Rest,
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    typed(1, TextOp::Delete, 1),
                    save(1),
                    Action::Rest,
                    newest("w6"),
                ],
            ),
        ),
        both(
            "Holon and a program change a page after its first read, then a stop",
            vec![
                Action::AtOnce,
                open(1),
                typed(1, TextOp::Edit, 0),
                Action::RunUntil(Kind::View),
                holon(HolonOp::SetTask, 0),
                late(1),
                Action::Stop,
                Action::Rest,
            ],
        ),
        both(
            "Holon changes a page after its first read, then a stop",
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::View),
                holon(HolonOp::SetTask, 0),
                Action::Stop,
                Action::Rest,
            ],
        ),
        both(
            "a program saves new lines into its slot, moves one, then saves the page",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    pair(1, TextOp::AddChild, 0, 3),
                    pair(1, TextOp::Add, 0, 4),
                    late(1),
                    pair(1, TextOp::MoveUnder, 0, 4),
                    save(1),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program types a line without its id one more time after a late save, then saves the page",
            after(
                late_saves_of_two_programs(),
                vec![typed(0, TextOp::Retype, 2), save(0), Action::DamageRows(0)],
            ),
        ),
        both(
            "the same, and the page shows the word one time",
            after(
                late_saves_of_two_programs(),
                vec![save(0), Action::DamageRows(0)],
            ),
        ),
        both(
            "a text without the id of a line goes over its value that is shown in part",
            after(
                vec![Action::AtOnce],
                after(
                    two_slots(),
                    vec![
                        Action::Rest,
                        holon(HolonOp::SetPart, 2),
                        Action::Rest,
                        save(0),
                        Action::Rest,
                    ],
                ),
            ),
        ),
        both(
            "a text without the id of a line goes over the page, and no value is shown in part",
            after(
                vec![Action::AtOnce],
                after(two_slots(), vec![Action::Rest, save(0), Action::Rest]),
            ),
        ),
        both(
            "a new line of a slot is in the page behind one more, and its parent is deleted",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::AddChild, 1),
                    holon(HolonOp::Delete, 1),
                    late(0),
                    typed(0, TextOp::Add, 0),
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a new line of a slot is in the page behind one more, then its parent is deleted",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::AddChild, 1),
                    late(0),
                    typed(0, TextOp::Add, 0),
                    save(0),
                    holon(HolonOp::Delete, 1),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a new line of a slot is in the page without the one above, and its parent is deleted",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::AddChild, 1),
                    typed(0, TextOp::Add, 0),
                    holon(HolonOp::Delete, 1),
                    late(0),
                    typed(0, TextOp::Delete, 0),
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a new line of a slot is in the page behind one more, and its parent stands",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::AddChild, 1),
                    late(0),
                    typed(0, TextOp::Add, 0),
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program saves a new line into its slot, then a longer one into the page",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::AddChild, 1),
                    late(0),
                    typed(0, TextOp::Append, 2),
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program saves a new line into its slot, then a shorter one into the page",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::AddChild, 1),
                    typed(0, TextOp::Append, 2),
                    late(0),
                    Action::Undo { buffer: 0 },
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program saves new lines into its slot, then the same text into the page",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    pair(1, TextOp::AddChild, 0, 3),
                    pair(1, TextOp::Add, 0, 4),
                    late(1),
                    save(1),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program adds a line and takes the id of another one away, and the last save of its slot comes first",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    typed(1, TextOp::Add, 1),
                    typed(1, TextOp::StripId, 4),
                    save(1),
                ],
            ),
        ),
        (
            "a program saves the page while the notes are lost, then Holon stops",
            Start::NotesLost,
            vec![
                Action::AtOnce,
                holon(HolonOp::SetShown, 0),
                open(0),
                holon(HolonOp::SetTask, 0),
                save(0),
                holon(HolonOp::Edit, 0),
                Action::Stop,
            ],
            Want::Nothing,
        ),
        both(
            "Holon types over a word of a slot, and a program saves this word one more time",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    holon(HolonOp::AddAfter, 0),
                    Action::ReleaseKind {
                        kind: Kind::Change,
                        fault: Fault::Late,
                    },
                    holon(HolonOp::EditBad, 3),
                    half(0, SaveHow::DeleteCreate),
                    Action::EndLate { at: 0 },
                ],
            ),
        ),
        both(
            "Holon types over a line before it reads the word of a slot, and a program saves this word one more time",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    holon(HolonOp::Edit, 2),
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::DeleteCreate,
                    },
                ],
            ),
        ),
        both(
            "Holon types over a word of a slot, and a program reads this and types the old word one more time",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    Action::Rest,
                    holon(HolonOp::Edit, 2),
                    Action::Rest,
                    open(2),
                    Action::Extra(Extra::Replace {
                        buffer: 2,
                        old: "w9",
                        new: "w8",
                    }),
                    save(2),
                ],
            ),
        ),
        both(
            "the save of a slot is cut in a letter, and the slot is the page",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    Action::Rest,
                    Action::CutSlots,
                    save(0),
                    open(2),
                    Action::CutSlots,
                    late(2),
                ],
            ),
        ),
        (
            "Holon edits a line while the title of a slot changes",
            Start::PageOnly,
            vec![
                open(1),
                typed(1, TextOp::Title, 0),
                late(1),
                holon(HolonOp::EditBad, 0),
            ],
            Want::Nothing,
        ),
        (
            "Holon edits a line with a good text while a title is saved late",
            Start::PageOnly,
            vec![
                open(1),
                typed(1, TextOp::Title, 0),
                late(1),
                holon(HolonOp::Edit, 0),
            ],
            Want::Lacks("a kept copy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a program types a word of the page one more time, and the base is not known",
            Start::BaseNotKnown,
            vec![
                open(1),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                typed(1, TextOp::Retype, 0),
                save(1),
                holon(HolonOp::Edit, 0),
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 1,
                    other: 2,
                },
                Action::Stop,
                Action::WatchLost,
                Action::DamageRows(2),
                Action::Rest,
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 2,
                    other: 6,
                },
                Action::Type {
                    buffer: 1,
                    op: TextOp::Append,
                    at: 5,
                    other: 6,
                },
                save(1),
            ],
            Want::Nothing,
        ),
        (
            "a program types a word of the page one more time, and Holon does not change the new line",
            Start::BaseNotKnown,
            vec![
                open(1),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                typed(1, TextOp::Retype, 0),
                save(1),
                holon(HolonOp::Edit, 0),
                Action::Holon {
                    op: HolonOp::SetShown,
                    at: 1,
                    other: 2,
                },
                Action::Stop,
                Action::WatchLost,
                Action::DamageRows(2),
                Action::Rest,
                Action::Type {
                    buffer: 1,
                    op: TextOp::Append,
                    at: 5,
                    other: 6,
                },
                save(1),
            ],
            Want::Nothing,
        ),
        (
            "a program saves the first page before its write has a known end",
            Start::FileOnly,
            vec![
                Action::AtOnce,
                Action::RunUntil(Kind::Change),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Release {
                    at: 0,
                    fault: Fault::Hang,
                },
                // Org reads a cut drawer as text, so this step does nothing
                // there.
                Action::Maybe(&Action::Open { buffer: 2 }),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                Action::Maybe(&Action::Save {
                    buffer: 2,
                    how: SaveHow::InPlace,
                }),
            ],
            Want::Nothing,
        ),
        (
            "both sides edit a line, and the file gives it the word of another line",
            Start::Both,
            vec![
                open(0),
                Action::Rest,
                holon(HolonOp::Edit, 0),
                Action::Extra(Extra::Text {
                    buffer: 0,
                    lines: "- w2 <<l1>>\n  - w2 <<l2>>\n",
                }),
                save(0),
                Action::Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        both(
            "Holon edits a line on a disk with a part that nobody can read, then it stops",
            vec![
                Action::AtOnce,
                holon(HolonOp::EditBold, 0),
                Action::Settle,
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Title, 0),
                Action::WatchLost,
                Action::Odd(super::case::Odd::PartUnreadable),
                holon(HolonOp::Edit, 0),
                Action::Stop,
            ],
        ),
        both(
            "a program saves the word of its slot into the page, then Holon types over it",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 310000)),
                vec![save(0), holon(HolonOp::EditBad, 3)],
            ),
        ),
        both(
            "two programs save one line late into two slots, one without its id, and a slot stays not freed",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 310_000)),
                vec![
                    open(0),
                    Action::ReleaseKind {
                        kind: Kind::FreeSlot,
                        fault: Fault::Never,
                    },
                    open(0),
                ],
            ),
        ),
        both(
            "Holon edits a line into a refused text before the first take-in is recorded, a crash, then it repairs the line",
            vec![
                Action::AtOnce,
                Action::Release {
                    at: 1,
                    fault: Fault::Before,
                },
                Action::RunUntil(Kind::Save),
                holon(HolonOp::EditBad, 0),
                Action::Release {
                    at: 0,
                    fault: Fault::None,
                },
                CRASH,
            ],
        ),
        both(
            "a program that read the page before a word of a slot stood there saves its old text over it",
            after(
                slots(2, 0),
                vec![
                    open(0),
                    Action::Advance { ms: 600_100 },
                    Action::Settle,
                    save(0),
                    Action::Rest,
                ],
            ),
        ),
        (
            "a program leaves the page without its last line break, and one types a broken text behind it",
            Start::Both,
            vec![
                Action::CutSlots,
                open(0),
                save(0),
                open(0),
                typed(0, TextOp::Garble, 0),
                save(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "Holon deletes a pasted line that only the memory of the store has, then a crash",
            vec![
                Action::AtOnce,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Action::ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Hang,
                },
                holon(HolonOp::Delete, 2),
                Action::Crash { back: 0 },
                Action::WatchLost,
                Action::Rest,
            ],
        ),
        both(
            "an older store, then a crash before the record of the first take-in is saved",
            after(
                first_slot_saved_last(0, 0),
                vec![
                    holon(HolonOp::AddChild, 3),
                    Action::Rest,
                    holon(HolonOp::Edit, 1),
                    Action::Rest,
                    Action::Crash { back: 1 },
                    save(0),
                    Action::RunUntil(Kind::Change),
                    Action::Crash { back: 0 },
                    Action::Rest,
                ],
            ),
        ),
        (
            "an older store has a line again that Holon deleted, and no text says so",
            Start::BaseNotKnown,
            vec![
                holon(HolonOp::Edit, 1),
                Action::RunUntil(Kind::LookAtSlot),
                open(1),
                typed(1, TextOp::StripId, 5),
                holon(HolonOp::Delete, 0),
                Action::Rest,
                half(1, SaveHow::DeleteCreate),
                Action::Crash { back: 2 },
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deleted a line, no save of the store is lost, and no text says so",
            Start::BaseNotKnown,
            vec![
                holon(HolonOp::Edit, 1),
                Action::RunUntil(Kind::LookAtSlot),
                open(1),
                typed(1, TextOp::StripId, 5),
                holon(HolonOp::Delete, 0),
                Action::Rest,
                half(1, SaveHow::DeleteCreate),
                Action::Crash { back: 0 },
                Action::Rest,
            ],
            Want::Nothing,
        ),
        (
            "Holon deletes a pasted line, the store is saved, then a crash",
            Start::Both,
            after(
                vec![Action::AtOnce],
                pasted_deleted_and_crash((TextOp::Edit, 0), 2, 3),
            ),
            Want::Lacks("Life", |n| n.what == What::Overruled(Overruled::Life)),
        ),
        (
            "Holon deletes a pasted line of a file with a saved record, the store is saved, then a crash",
            Start::Both,
            after(
                vec![Action::Rest, Action::AtOnce],
                pasted_deleted_and_crash((TextOp::Add, 3), 3, 4),
            ),
            Want::Has("Life", |n| n.what == What::Overruled(Overruled::Life)),
        ),
        both(
            "a program changes a line without an id and types a new one below it, late into a slot",
            changed_late(true, 5),
        ),
        both(
            "a program changes a line without an id, late into a slot",
            changed_late(false, 3),
        ),
        both(
            "a program takes a line without an id to another place and changes it, late into a slot",
            moved_and_changed_late(),
        ),
        both(
            "of two slots the one saved first is saved again, and the other one ends before the job for it",
            after(
                first_slot_saved_last(1, 0),
                vec![
                    holon(HolonOp::Edit, 2),
                    Action::ReleaseKind {
                        kind: Kind::Read,
                        fault: Fault::Before,
                    },
                    Action::Advance { ms: 600_100 },
                    late(1),
                    open(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            CLOSED_COPY_OF_A_SLOT,
            after(
                first_slot_saved_last(1, 0),
                vec![
                    Action::Close { at: 0 },
                    open(0),
                    holon(HolonOp::Edit, 20),
                    typed(0, TextOp::Edit, 20),
                    save(0),
                    Action::Settle,
                    Action::CloseCopy { at: 1 },
                    Action::Rest,
                ],
            ),
        ),
        both(
            "the same 310 s later, and a look at the slot fails",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(1, 310_000)),
                vec![
                    Action::Advance { ms: 600_100 },
                    Action::Release {
                        at: 3,
                        fault: Fault::Before,
                    },
                    Action::Rest,
                ],
            ),
        ),
        both(
            "two slots, the earlier one shows the line without its id",
            one_line_in_two_slots(0, 2, None),
        ),
        both(
            "two slots, the earlier one shows the line without its id, then its text goes over the page",
            one_line_in_two_slots(0, 2, Some(1)),
        ),
        both(
            "two slots, the later one shows the line without its id",
            one_line_in_two_slots(1, 2, None),
        ),
        both(
            "two slots, both show the line with its id",
            one_line_in_two_slots(0, 1, None),
        ),
        both(
            "a slot without the id of a line, then the other slot is saved again and goes over the page",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 310_000)),
                vec![late(1), save(1), Action::Rest],
            ),
        ),
        both(
            "two programs save one line late, and one pastes a line with its id and saves over the page",
            pasted_beside_two_slots(310_000),
        ),
        both("the same at once", pasted_beside_two_slots(0)),
        both(
            "two programs save old texts into the page, the first one over the word of a slot",
            after(
                first_slot_saved_last(1, 0),
                vec![open(2), Action::Settle, save(2), save(1), Action::Rest],
            ),
        ),
        (
            "a person and an agent answer three times while the folder is gone",
            Start::PageOnly,
            answers_while_the_folder_is_gone(&[false, true], 3, vec![]),
            Want::Nothing,
        ),
        (
            "a person gives the same answer two times while the folder is gone",
            Start::PageOnly,
            answers_while_the_folder_is_gone(&[false, false], 2, vec![]),
            Want::Nothing,
        ),
        (
            "a crash forgets the answers that wait while the folder is gone",
            Start::PageOnly,
            answers_while_the_folder_is_gone(
                &[false, true],
                3,
                vec![CRASH, Action::Extra(Extra::AnswersWait(0))],
            ),
            Want::Nothing,
        ),
        (
            "Holon deletes a new line of a file without a record after the crash",
            Start::Both,
            after(
                vec![Action::AtOnce],
                landed_then_crash(
                    true,
                    vec![
                        holon(HolonOp::Delete, 2),
                        Action::Extra(Extra::DeletionNoted(false)),
                    ],
                ),
            ),
            Want::Lacks("Life", |n| n.what == What::Overruled(Overruled::Life)),
        ),
        (
            "Holon deletes a new line of a file with a saved record after the crash",
            Start::Both,
            after(
                vec![
                    Action::Rest,
                    Action::AtOnce,
                    open(0),
                    typed(0, TextOp::Add, 3),
                    save(0),
                ],
                landed_then_crash(
                    false,
                    vec![
                        holon(HolonOp::Delete, 3),
                        Action::Extra(Extra::DeletionNoted(true)),
                    ],
                ),
            ),
            Want::Has("Life", |n| n.what == What::Overruled(Overruled::Life)),
        ),
        (
            "Holon moves a line, and a program takes the line before it away",
            Start::NotesLost,
            vec![
                open(1),
                Action::Settle,
                holon(HolonOp::AddAfter, 3),
                typed(1, TextOp::Unwrap, 3),
                Action::Holon {
                    op: HolonOp::MoveUnder,
                    at: 3,
                    other: 2,
                },
                late(1),
                Action::DamageRows(0),
                Action::Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a program types a word into a slot and deletes the line, the copy before its take-in fails",
            after(
                first_slot_saved_last(2, 310_000),
                vec![
                    Action::RunUntil(Kind::Keep),
                    typed(0, TextOp::Delete, 2),
                    late(0),
                    Action::Release {
                        at: 0,
                        fault: Fault::Before,
                    },
                    Action::Rest,
                ],
            ),
        ),
        (
            "Holon edits a line after a first take-in whose record was not saved, then a stop",
            Start::FileOnly,
            edit_and_stop(true),
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "Holon edits a line after a first take-in whose record was saved, then a stop",
            Start::FileOnly,
            edit_and_stop(false),
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        both(
            "a program takes its word in a slot back, and another one types beside the line without its id",
            after(
                after(vec![Action::AtOnce], first_slot_saved_last(2, 0)),
                vec![
                    Action::Undo { buffer: 1 },
                    late(1),
                    holon(HolonOp::Edit, 0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a program types a value into a line without an id that Holon brings back",
            vec![
                Action::AtOnce,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Action::ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Action::Crash { back: 0 },
                holon(HolonOp::AddAfter, 5),
                Action::Rest,
                holon(HolonOp::Delete, 3),
                Action::Rest,
                typed(0, TextOp::SetShown, 2),
                holon(HolonOp::BringBack, 0),
                save(0),
                Action::Rest,
            ],
        ),
        both(
            "a program deletes its line in the page before Holon reads the words of two slots for it",
            deleted_before_the_slots(true),
        ),
        both(
            "a program deletes its line in the page before Holon reads the word of its slot for it",
            deleted_before_the_slots(false),
        ),
    ];
    cases.push(both(
        "an older store brings back a line the format cannot write, and Holon types over it at the rest",
        older_store_bad_line_repaired(),
    ));
    cases.extend(value_of_a_brought_back_line());
    cases.extend(late_save_of_the_first_text());
    cases
}

/// The smallest input of a random red, word for word: an older store brings
/// back a line the format cannot write, and Holon repairs it at the rest.
fn older_store_bad_line_repaired() -> Vec<Action> {
    use Action::*;

    use super::fault_cases::Extra as X;
    vec![
        Open { buffer: 0 },
        Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Settle,
        Open { buffer: 1 },
        Holon {
            op: HolonOp::Edit,
            at: 0,
            other: 0,
        },
        Settle,
        Rest,
        DamagePage {
            at: 1,
            lines_gone: false,
        },
        Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        },
        Late { buffer: 0 },
        Extra(X::Pass { ms: 2000 }),
        Type {
            buffer: 1,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        },
        Late { buffer: 1 },
        Extra(X::Pass { ms: 0 }),
        Type {
            buffer: 0,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        },
        Late { buffer: 0 },
        Extra(X::SlotsWait { older: 0, newer: 1 }),
        DamagePage {
            at: 1,
            lines_gone: false,
        },
        Maybe(&DeleteFile),
        Maybe(&Holon {
            op: HolonOp::BringBack,
            at: 0,
            other: 0,
        }),
        Maybe(&Holon {
            op: HolonOp::SetTask,
            at: 0,
            other: 0,
        }),
        Maybe(&Finish { buffer: 0 }),
        Open { buffer: 0 },
        Maybe(&Holon {
            op: HolonOp::EditBad,
            at: 0,
            other: 0,
        }),
        Maybe(&Holon {
            op: HolonOp::BringBack,
            at: 0,
            other: 0,
        }),
        Stop,
        Maybe(&Finish { buffer: 0 }),
        Open { buffer: 0 },
        Maybe(&DeleteFile),
        Maybe(&DeleteFile),
        Odd(super::case::Odd::PartUnreadable),
        Maybe(&RunUntil(Kind::RemoveSlot)),
        Maybe(&Release {
            at: 3,
            fault: Fault::None,
        }),
        Maybe(&Holon {
            op: HolonOp::Delete,
            at: 6,
            other: 3,
        }),
        Rest,
        Crash { back: 1 },
        FolderGone,
        Maybe(&Release {
            at: 2,
            fault: Fault::Late,
        }),
        Maybe(&Release {
            at: 1,
            fault: Fault::After,
        }),
        Maybe(&Release {
            at: 2,
            fault: Fault::None,
        }),
        Maybe(&Release {
            at: 3,
            fault: Fault::Hang,
        }),
        Maybe(&Deliver {
            at: 1,
            double: false,
        }),
        DamageRows(3),
        Maybe(&Release {
            at: 1,
            fault: Fault::None,
        }),
        Maybe(&Release {
            at: 3,
            fault: Fault::Before,
        }),
        Maybe(&Release {
            at: 1,
            fault: Fault::None,
        }),
        Maybe(&Type {
            buffer: 0,
            op: TextOp::Add,
            at: 3,
            other: 5,
        }),
        Maybe(&EndLate { at: 2 }),
        Maybe(&EndLate { at: 0 }),
        DamagePage {
            at: 4,
            lines_gone: false,
        },
        Open { buffer: 0 },
        Maybe(&DeleteFile),
        Maybe(&Type {
            buffer: 1,
            op: TextOp::SetShown,
            at: 5,
            other: 7,
        }),
        FolderGone,
        Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        Maybe(&Deliver {
            at: 3,
            double: false,
        }),
        Maybe(&Type {
            buffer: 1,
            op: TextOp::Unwrap,
            at: 1,
            other: 5,
        }),
        Maybe(&Deliver {
            at: 3,
            double: true,
        }),
        Maybe(&Answer {
            at: 1,
            pick: 1,
            agent: true,
            old: false,
        }),
        Maybe(&Deliver {
            at: 0,
            double: false,
        }),
        CutSlots,
        Stop,
        Maybe(&Answer {
            at: 2,
            pick: 2,
            agent: false,
            old: false,
        }),
        Maybe(&Release {
            at: 1,
            fault: Fault::None,
        }),
        Late { buffer: 0 },
        Maybe(&Type {
            buffer: 2,
            op: TextOp::Edit,
            at: 0,
            other: 0,
        }),
    ]
}

/// Holon and the page have the value w4 at the second line. Its program takes
/// it away, then Holon deletes the line and brings it back.
fn value_of_a_brought_back_line() -> Vec<Example> {
    let asked = |word| Action::Extra(Extra::Excused(word, None));
    let undo = || Action::Undo { buffer: 0 };
    let excused = |word, why| Action::Extra(Extra::Excused(word, Some(why)));
    let saved_value = || {
        vec![
            open(0),
            typed(0, TextOp::SetShown, 1),
            save(0),
            Action::Settle,
        ]
    };
    // Buffer `by` saves in two halves, and Holon brings the line back between
    // them.
    let between = |by, how, then: Vec<Action>| {
        let mut steps = vec![Action::Save { buffer: by, how }];
        steps.extend([holon(HolonOp::Delete, 1), holon(HolonOp::BringBack, 0)]);
        steps.push(Action::Finish { buffer: by });
        after(steps, then)
    };
    let back = |taken_away: Vec<Action>, then: Vec<Action>| {
        let start = vec![
            open(0),
            typed(0, TextOp::SetShown, 1),
            save(0),
            Action::Settle,
        ];
        let holon = vec![holon(HolonOp::Delete, 1), holon(HolonOp::BringBack, 0)];
        after(after(start, taken_away), after(holon, then))
    };
    vec![
        both(
            "Holon brings a line back with a value that a program took away",
            back(vec![undo(), save(0)], vec![Action::Rest]),
        ),
        both(
            "Holon brings a line back with a value that a program typed over",
            back(
                vec![typed(0, TextOp::SetShown, 1), save(0)],
                vec![asked("w5"), Action::Rest],
            ),
        ),
        both(
            "Holon brings a line back with its value, a program took it away and did not save",
            back(
                vec![undo()],
                vec![
                    asked("w4"),
                    Action::Rest,
                    Action::Extra(Extra::WordKept("w4")),
                ],
            ),
        ),
        both(
            "Holon brings a line back whose value a program took away, and types a new value",
            back(
                vec![undo(), save(0)],
                vec![
                    holon(HolonOp::SetShown, 1),
                    asked("w7"),
                    Action::Rest,
                    Action::Extra(Extra::WordKept("w7")),
                ],
            ),
        ),
        both(
            "Holon brings a line back with a value that a program took away in two halves",
            back(
                vec![
                    undo(),
                    Action::Save {
                        buffer: 0,
                        how: SaveHow::DeleteCreate,
                    },
                    Action::Finish { buffer: 0 },
                ],
                vec![Action::Rest],
            ),
        ),
        both(
            "Holon brings a line back with a value that a program took away, and the core read the page before",
            after(
                vec![Action::AtOnce],
                back(
                    vec![undo(), save(0), Action::RunUntil(Kind::View)],
                    vec![Action::Rest],
                ),
            ),
        ),
        both(
            "Holon brings a line back with a value that a program took away, and the core takes the page in",
            after(
                vec![Action::AtOnce],
                back(
                    vec![undo(), save(0), Action::RunUntil(Kind::Apply)],
                    vec![Action::Rest],
                ),
            ),
        ),
        both(
            "Holon brings a line back with a value that an older program saved over",
            vec![
                open(1),
                open(0),
                typed(0, TextOp::SetShown, 1),
                save(0),
                Action::Settle,
                typed(1, TextOp::Edit, 0),
                save(1),
                holon(HolonOp::Delete, 1),
                holon(HolonOp::BringBack, 0),
                excused("w4", Why::OldBuffer),
                Action::Rest,
            ],
        ),
        (
            "Holon brings a line back with its value, then the person deletes the page that lacks it",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::SetShown, 1),
                save(0),
                Action::Settle,
                holon(HolonOp::Edit, 0),
                Action::ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Late,
                },
                undo(),
                save(0),
                holon(HolonOp::Delete, 1),
                holon(HolonOp::BringBack, 0),
                Action::DeleteFile,
                asked("w4"),
                Action::Rest,
            ],
            Want::Stays("that the page has no file", gone_with_news),
        ),
        both(
            "Holon brings a line back with its own value that the page never had",
            vec![
                Action::AtOnce,
                Action::Rest,
                open(0),
                holon(HolonOp::SetShown, 1),
                save(0),
                holon(HolonOp::Delete, 1),
                holon(HolonOp::BringBack, 0),
                asked("w4"),
                Action::Rest,
                Action::Extra(Extra::WordKept("w4")),
            ],
        ),
        both(
            "Holon brings a line back between two halves of a save that takes its value away, the name is gone",
            after(
                after(saved_value(), vec![undo()]),
                between(
                    0,
                    SaveHow::DeleteCreate,
                    vec![excused("w4", Why::Removed), Action::Rest],
                ),
            ),
        ),
        both(
            "Holon brings a line back between two halves of a save that takes its value away, the page is empty",
            after(
                after(saved_value(), vec![undo()]),
                between(
                    0,
                    SaveHow::EmptyThenWrite,
                    vec![excused("w4", Why::Removed), Action::Rest],
                ),
            ),
        ),
        both(
            "Holon brings a line back between two halves of a save that keeps its value",
            after(
                after(saved_value(), vec![typed(0, TextOp::Edit, 0)]),
                between(
                    0,
                    SaveHow::DeleteCreate,
                    vec![
                        asked("w4"),
                        Action::Rest,
                        Action::Extra(Extra::WordKept("w4")),
                    ],
                ),
            ),
        ),
        both(
            "Holon brings a line back between two halves of a save of an older program",
            after(
                after(
                    after(vec![open(1)], saved_value()),
                    vec![typed(1, TextOp::Edit, 0)],
                ),
                between(
                    1,
                    SaveHow::DeleteCreate,
                    vec![excused("w4", Why::OldBuffer), Action::Rest],
                ),
            ),
        ),
        both(
            "Holon brings a line back, then a program that had read its value saves without it",
            after(
                after(
                    saved_value(),
                    vec![
                        undo(),
                        holon(HolonOp::Delete, 1),
                        holon(HolonOp::BringBack, 0),
                        asked("w4"),
                    ],
                ),
                vec![save(0), excused("w4", Why::Removed), Action::Rest],
            ),
        ),
        both(
            "a program takes a value away after Holon deleted the line, then Holon brings it back",
            vec![
                open(0),
                typed(0, TextOp::SetShown, 1),
                save(0),
                Action::Settle,
                undo(),
                holon(HolonOp::Delete, 1),
                save(0),
                holon(HolonOp::BringBack, 0),
                Action::Rest,
            ],
        ),
    ]
}

/// The person deletes the page before the core could read the late save: only
/// what this save did is undone.
fn late_save_of_the_first_text() -> Vec<Example> {
    let asked = |word| Action::Extra(Extra::Excused(word, None));
    let late_then_deleted = |mid: Vec<Action>, then: Vec<Action>| {
        let change = Action::ReleaseKind {
            kind: Kind::Change,
            fault: Fault::Late,
        };
        let start = vec![Action::AtOnce, open(2), save(2), change];
        let end = after(vec![late(2), Action::DeleteFile], then);
        after(after(start, mid), end)
    };
    vec![
        (
            "a late save of the first text over a word of Holon, then the person deletes the page",
            Start::NotesLost,
            late_then_deleted(vec![holon(HolonOp::Edit, 0)], vec![Action::Rest]),
            Want::Stays("that the page has no file", gone_with_news),
        ),
        (
            "a late save of the first text, the person deletes the page, then Holon types over it",
            Start::NotesLost,
            late_then_deleted(
                vec![holon(HolonOp::Edit, 0)],
                vec![holon(HolonOp::Edit, 0), Action::Rest],
            ),
            Want::Stays("that the page has no file", gone_with_news),
        ),
        (
            "a late save of the first text, then the person deletes the page",
            Start::NotesLost,
            late_then_deleted(
                vec![],
                vec![asked("w1"), Action::Rest, Action::Extra(Extra::PageGone)],
            ),
            Want::Nothing,
        ),
        both(
            "a program types its first word again over a word of Holon",
            vec![
                open(2),
                typed(2, TextOp::Edit, 0),
                save(2),
                Action::Settle,
                holon(HolonOp::Edit, 0),
                Action::Undo { buffer: 2 },
                save(2),
                asked("w1"),
                Action::Rest,
            ],
        ),
    ]
}

/// A program types behind the line without an id that it opened, with `add`
/// also a new line below it, and saves after its page became a slot. Then the
/// page has `lines` lines.
fn changed_late(add: bool, lines: usize) -> Vec<Action> {
    let mut steps = vec![
        Action::AtOnce,
        open(0),
        holon(HolonOp::Edit, 0),
        Action::Settle,
        typed(0, TextOp::Append, 2),
    ];
    if add {
        steps.push(typed(0, TextOp::Add, 3));
    }
    steps.extend([late(0), Action::Rest, Action::Extra(Extra::Lines(lines))]);
    steps
}

/// An old answer about the page, then one for each of `agents` while the folder
/// is gone. The file of the page is cut in a letter. So many different
/// answers wait at the end, and none after the rest.
fn answers_while_the_folder_is_gone(
    agents: &[bool],
    waits: usize,
    then: Vec<Action>,
) -> Vec<Action> {
    let answer = |agent, old| Action::Answer {
        at: 0,
        pick: 0,
        agent,
        old,
    };
    let mut steps = vec![
        open(0),
        Action::CutSlots,
        save(0),
        Action::ReleaseKind {
            kind: Kind::Read,
            fault: Fault::Before,
        },
        holon(HolonOp::AddAfter, 0),
        Action::Settle,
        answer(false, true),
        Action::Odd(super::case::Odd::SecondName),
        Action::FolderGone,
        Action::WatchLost,
    ];
    steps.extend(agents.iter().map(|&agent| answer(agent, false)));
    steps.extend([
        Action::Extra(Extra::Pass { ms: 66_000 }),
        Action::Extra(Extra::AnswersWait(waits)),
    ]);
    steps.extend(then);
    steps.extend([Action::Rest, Action::Extra(Extra::AnswersWait(0))]);
    steps
}

/// A program takes the line without an id that it opened to another place,
/// types behind it and saves after its page became a slot.
fn moved_and_changed_late() -> Vec<Action> {
    vec![
        Action::AtOnce,
        open(0),
        typed(0, TextOp::Edit, 0),
        save(0),
        Action::ReleaseKind {
            kind: Kind::Read,
            fault: Fault::Before,
        },
        holon(HolonOp::Edit, 0),
        open(2),
        typed(2, TextOp::MoveUnder, 3),
        Action::Settle,
        typed(2, TextOp::Append, 3),
        late(2),
        Action::Rest,
    ]
}

/// The Apply of a new line without an id lands and has no end, then a crash.
/// `read_fails`: a write of the page reads it before the crash and fails, else
/// the store saves the new line before it.
fn landed_then_crash(read_fails: bool, then: Vec<Action>) -> Vec<Action> {
    let mut steps = vec![Action::ReleaseKind {
        kind: Kind::Apply,
        fault: Fault::Hang,
    }];
    steps.push(match read_fails {
        true => Action::ReleaseKind {
            kind: Kind::Read,
            fault: Fault::Before,
        },
        false => release(Kind::Save),
    });
    steps.push(CRASH);
    steps.extend(then);
    steps.push(Action::Rest);
    steps
}

/// The Apply of a new line without an id hangs, Holon deletes the line `at`,
/// and after the crash the page has `lines` lines again.
fn pasted_deleted_and_crash((op, place): (TextOp, usize), at: usize, lines: usize) -> Vec<Action> {
    vec![
        open(0),
        typed(0, op, place),
        save(0),
        Action::ReleaseKind {
            kind: Kind::Apply,
            fault: Fault::Hang,
        },
        holon(HolonOp::Delete, at),
        Action::Advance { ms: 60_100 },
        Action::ReleaseKind {
            kind: Kind::Save,
            fault: Fault::None,
        },
        Action::Crash { back: 0 },
        Action::WatchLost,
        Action::Rest,
        Action::Extra(Extra::Lines(lines)),
    ]
}

/// A program types a word into its slot and then deletes the line in the page,
/// and the core reads the slots only after that. `two`: another program has a
/// word for this line in its own slot.
fn deleted_before_the_slots(two: bool) -> Vec<Action> {
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let start = match two {
        true => first_slot_saved_last(2, 0),
        false => after(
            two_slots(),
            vec![
                Action::Rest,
                damage(),
                typed(0, TextOp::Edit, 2),
                late(0),
                Action::Extra(Extra::Pass { ms: 2_000 }),
                typed(0, TextOp::Edit, 2),
                late(0),
                damage(),
            ],
        ),
    };
    after(
        after(vec![Action::AtOnce], start),
        vec![
            Action::Deliver {
                at: 0,
                double: false,
            },
            Action::Release {
                at: 0,
                fault: Fault::Hang,
            },
            Action::Extra(Extra::Pass { ms: 297_000 }),
            typed(0, TextOp::Delete, 2),
            save(0),
            Action::Rest,
        ],
    )
}

fn edit_and_stop(folder_gone: bool) -> Vec<Action> {
    let mut steps = vec![
        Action::AtOnce,
        Action::Release {
            at: 1,
            fault: Fault::None,
        },
    ];
    if folder_gone {
        steps.extend([
            Action::ReleaseKind {
                kind: Kind::Save,
                fault: Fault::Before,
            },
            Action::FolderGone,
            // The take-in ends, and its record is not saved.
            Action::Extra(Extra::Pass { ms: 60_100 }),
        ]);
    } else {
        steps.push(Action::Settle);
    }
    after(
        steps,
        vec![holon(HolonOp::Edit, 0), Action::Stop, Action::Rest],
    )
}

/// A call of the write of a page passes the limit of its job, then a stop: the
/// stop ends the call, and the file has the edit after the stop.
fn writes_past_the_limit() -> Vec<Example> {
    let calls = [
        ("Read", Kind::Read),
        ("View", Kind::View),
        ("Save", Kind::Save),
        ("FreeSlot", Kind::FreeSlot),
        ("SaveRecords", Kind::SaveRecords),
        ("Change", Kind::Change),
    ];
    calls
        .into_iter()
        .map(|(call, kind)| {
            let name =
                format!("the call {call} of a write passes the limit of its job, then a stop");
            both(
                Box::leak(name.into_boxed_str()),
                vec![
                    holon(HolonOp::SetShown, 0),
                    Action::RunUntil(kind),
                    Action::Advance { ms: 600_100 },
                    Action::Stop,
                    Action::Rest,
                ],
            )
        })
        .collect()
}

/// A line or a page goes in the file and comes back with its old text.
fn hidden_values_come_back() -> Vec<Example> {
    use Action::Rest;
    let crash = || Action::Crash { back: 0 };
    let set = |at| holon(HolonOp::SetHidden, at);
    let back = |lines, way| {
        [
            Rest,
            Action::Extra(Extra::HiddenBack {
                lines,
                count: super::driver::HIDDEN_BACK,
                way,
            }),
            Action::Extra(Extra::LinesStand),
        ]
    };
    let remember = || Action::Extra(Extra::RememberLines);
    let line = |restart: Option<Action>, way| {
        let mut steps = vec![set(1), Rest, remember(), open(0)];
        steps.extend([typed(0, TextOp::Delete, 1), save(0), Rest]);
        steps.extend(restart);
        steps.extend([Action::Undo { buffer: 0 }, save(0)]);
        steps.extend(back(1, way));
        steps
    };
    let page = |restart: Option<Action>, way| {
        let mut steps = vec![set(0), set(2), Rest, remember()];
        steps.extend([Action::Extra(Extra::FileAway), Rest]);
        steps.push(Action::Extra(Extra::PageGone));
        steps.extend(restart);
        steps.push(Action::Extra(Extra::FileAgain));
        steps.extend(back(2, way));
        steps
    };
    vec![
        both(
            "a program deletes a line with a hidden value and undoes it",
            line(None, "a deleted line is undone in the editor"),
        ),
        both(
            "a program deletes a line with a hidden value and undoes it after a restart",
            line(Some(crash()), "a deleted line is undone after a restart"),
        ),
        both(
            "the file of a page with hidden values goes and comes back",
            page(None, "a page file comes back"),
        ),
        both(
            "the file of a page with hidden values goes and comes back after a restart",
            page(Some(crash()), "a page file comes back after a restart"),
        ),
    ]
}

/// The user deletes a line with a hidden value in Holon, and a window that was
/// opened before puts it back into the file.
fn hidden_values_that_nobody_has() -> Vec<Example> {
    use Action::Rest;
    let life: fn(&Notice) -> bool = |n| n.what == What::Overruled(Overruled::Life);
    let steps = |restart: Option<Action>, way| {
        let mut steps = vec![holon(HolonOp::SetHidden, 1), Rest, open(0)];
        steps.extend([holon(HolonOp::Delete, 1), Rest]);
        steps.extend(restart.map(|crash| [crash, Rest]).into_iter().flatten());
        steps.extend([typed(0, TextOp::Edit, 0), save(0), Rest]);
        steps.push(Action::Extra(Extra::HiddenBack {
            lines: 1,
            count: super::rest::HIDDEN_NOT_BACK,
            way,
        }));
        steps
    };
    vec![
        (
            "an old window puts back a line that the user deleted in Holon",
            Start::Both,
            steps(None, "from an old window"),
            Want::Has("Life", life),
        ),
        (
            "an old window puts back a line that the user deleted in Holon before a restart",
            Start::Both,
            steps(
                Some(Action::Crash { back: 0 }),
                "from an old window after a restart",
            ),
            Want::Has("Life", life),
        ),
        (
            "a program makes the file of a deleted page with a hidden value again",
            Start::Both,
            vec![
                holon(HolonOp::SetHidden, 1),
                Rest,
                open(0),
                Action::DeletePage,
                Rest,
                Action::Extra(Extra::PageGone),
                Action::Advance { ms: 600_100 },
                Rest,
                Action::Save {
                    buffer: 0,
                    how: SaveHow::Rename,
                },
                Rest,
                Action::Extra(Extra::HiddenBack {
                    lines: 1,
                    count: super::rest::HIDDEN_NOT_BACK_PAGE,
                    way: "from a new file of the page",
                }),
            ],
            Want::Lacks("of any kind", |_| true),
        ),
    ]
}

pub fn fault_cases() -> Vec<Example> {
    use Action::*;
    let put_back = |n: &holon_file_sync::notice::Notice| n.what == What::PutBack;
    let kept = |n: &holon_file_sync::notice::Notice| matches!(n.what, What::KeptCopy { .. });
    // The page of Holon gets a refused text while the page file is taken in.
    // Holon then changes a line of this take-in and repairs the refused text.
    // The disk cuts the line break of the page file off, and the person takes
    // the text of Holon.
    let taken_beside_refused = |op, typing: Vec<Action>| {
        let mut steps = vec![
            AtOnce,
            holon(HolonOp::Edit, 0),
            ReleaseKind {
                kind: Kind::View,
                fault: Fault::Before,
            },
            RunUntil(Kind::Apply),
            holon(HolonOp::EditBad, 5),
            Settle,
            holon(op, 2),
            open(1),
            CutSlots,
            save(1),
            holon(HolonOp::Edit, 1),
            Settle,
            open(1),
            Action::Answer {
                at: 0,
                pick: 0,
                agent: false,
                old: false,
            },
        ];
        steps.extend(typing);
        steps.extend([save(1), Rest]);
        steps
    };
    let later_title = |holon_step: Option<Action>| {
        let mut steps = first_slot_saved_last(1, 0);
        steps.extend([typed(1, TextOp::Title, 0), late(1)]);
        steps.extend(holon_step);
        steps.push(Rest);
        steps
    };
    let later_value = |op| {
        let mut steps = first_slot_saved_last(1, 0);
        steps.extend([
            typed(0, TextOp::SetShown, 0),
            holon(op, 2),
            late(0),
            Advance { ms: 600_100 },
        ]);
        steps
    };
    let mut cases = vec![
        both(
            "Holon typed over a word of a take-in beside a refused text, an answer puts the file text aside, and a program saves it again",
            taken_beside_refused(HolonOp::Edit, vec![]),
        ),
        both(
            "the same, and Holon deleted the line",
            taken_beside_refused(HolonOp::Delete, vec![]),
        ),
        (
            "the same with a new word of the program: it is in a copy",
            Start::Both,
            taken_beside_refused(HolonOp::Edit, vec![typed(1, TextOp::Edit, 1)]),
            Want::Has("a kept copy", kept),
        ),
        both(
            "the later slot text has a new title, and the page of Holon has a refused text",
            later_title(Some(holon(HolonOp::EditBad, 2))),
        ),
        both(
            "the later slot text has a new title, and Holon can write the page: the title goes in",
            later_title(Some(holon(HolonOp::Edit, 2))),
        ),
        both(
            "a program sets a value in the later slot text, and the page of Holon has a refused text: the value stays in the copy",
            later_value(HolonOp::EditBad),
        ),
        both(
            "the same, and Holon can write the page: the value goes in",
            later_value(HolonOp::Edit),
        ),
        both(
            "the later slot text has a new title, and Holon does nothing: the title goes in",
            later_title(None),
        ),
        both(
            "Holon adds a line, a stop before the exchange, then an old buffer without that line",
            vec![
                open(0),
                holon(HolonOp::AddAfter, 0),
                RunUntil(Kind::Change),
                CRASH,
                typed(0, TextOp::Append, 1),
                save(0),
                Rest,
            ],
        ),
        (
            "a late save into a slot lacks a line",
            Start::Both,
            after(
                slot_open(),
                vec![typed(0, TextOp::Delete, 1), late(0), Rest],
            ),
            Want::Lacks("PutBack", put_back),
        ),
        (
            "a slot text without a line is taken in, then the same slot again with it",
            Start::Both,
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Delete, 1),
                    late(0),
                    TO_THE_LOOK,
                    Settle,
                    Undo { buffer: 0 },
                    late(0),
                    Rest,
                ],
            ),
            Want::Lacks("PutBack", put_back),
        ),
        both(
            "two take-ins of one slot, between them Holon edits the line of the first one",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Rest,
                    // The slot is gone after that rest.
                    open(0),
                    holon(HolonOp::Edit, 0),
                    Settle,
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    TO_THE_LOOK,
                    Settle,
                    holon(HolonOp::Edit, 1),
                    Settle,
                    typed(0, TextOp::Edit, 2),
                    late(0),
                    Rest,
                ],
            ),
        ),
        both(
            "an old buffer is saved while the page is off its path",
            vec![
                open(0),
                typed(0, TextOp::Edit, 1),
                holon(HolonOp::Edit, 0),
                release(Kind::Change),
                save(0),
                Rest,
            ],
        ),
        both(
            "Holon sets a shown field while the user deletes its line",
            vec![
                open(0),
                holon(HolonOp::SetShown, 1),
                typed(0, TextOp::Delete, 1),
                save(0),
                Rest,
            ],
        ),
        both(
            "an hour of sleep, then a late save into a slot",
            after(
                slot_open(),
                vec![
                    Sleep { ms: 3_600_000 },
                    TO_THE_LOOK,
                    Settle,
                    Extra(self::Extra::HoldsFile { buffer: 0 }),
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Rest,
                ],
            ),
        ),
        both(
            "the event of a save is lost",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Lose { at: 0 },
                Rest,
            ],
        ),
        (
            "the records cannot be saved at the first take-in, then a stop and an edit in the file",
            Start::FileOnly,
            vec![
                AtOnce,
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Before,
                },
                // The next try to save the records comes after 5 s.
                Extra(self::Extra::Pass { ms: 1_000 }),
                CRASH,
                open(0),
                typed(0, TextOp::Edit, 2),
                save(0),
                Rest,
                Extra(self::Extra::Lines(3)),
            ],
            Want::Nothing,
        ),
        both(
            "two slots get another text of one line, the older slot first",
            after(
                two_slots(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    typed(1, TextOp::Edit, 1),
                    late(1),
                    Rest,
                ],
            ),
        ),
        both(
            "two slots get another text of one line, the newer slot first",
            after(
                two_slots(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    typed(1, TextOp::Edit, 1),
                    late(1),
                    late(0),
                    Rest,
                ],
            ),
        ),
        both(
            "two slots get another text of one line, then a stop and a start",
            after(
                two_slots(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    typed(1, TextOp::Edit, 1),
                    late(1),
                    CRASH,
                    Rest,
                ],
            ),
        ),
        both(
            "a late save into a slot, then the same line in the page",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    open(1),
                    typed(1, TextOp::Edit, 1),
                    save(1),
                    Rest,
                ],
            ),
        ),
        both(
            "the text of a slot waits for its second, then the same line in the page",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    TO_THE_LOOK,
                    release(Kind::LookAtSlot),
                    open(1),
                    typed(1, TextOp::Edit, 1),
                    save(1),
                    Rest,
                ],
            ),
        ),
        both(
            "a save in the page, then a late save of the same line into a slot",
            after(
                slot_open(),
                vec![
                    open(1),
                    typed(1, TextOp::Edit, 1),
                    save(1),
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Rest,
                ],
            ),
        ),
        both(
            "a write stops in the middle of a word",
            stop_in_a_part(2, "- w"),
        ),
        both(
            "a write stops in the middle of an id",
            stop_in_a_part(2, "<<l"),
        ),
        both("a write stops between two lines", stop_in_a_part(2, ">>")),
        both("a write stops in the head", stop_in_a_part(0, "#+I")),
        both(
            "a stop before the record of a take-in, then the user types the line again",
            after(
                stop_before_the_record(),
                vec![typed(0, TextOp::Edit, 0), save(0), Rest],
            ),
        ),
        both(
            "a stop before the record of a take-in, then the user takes the edit back",
            after(
                stop_before_the_record(),
                vec![Undo { buffer: 0 }, save(0), Rest],
            ),
        ),
        both(
            "a stop before the record of a take-in, then the user deletes the line",
            after(
                stop_before_the_record(),
                vec![typed(0, TextOp::Delete, 1), save(0), Rest],
            ),
        ),
        both(
            "a stop before the record of a take-in, then both sides edit the line",
            after(
                stop_before_the_record(),
                vec![
                    holon(HolonOp::Edit, 0),
                    typed(0, TextOp::Edit, 0),
                    save(0),
                    Rest,
                ],
            ),
        ),
        both(
            "Holon edits the line that a take-in changes",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                RunUntil(Kind::Apply),
                holon(HolonOp::Edit, 0),
                Rest,
            ],
        ),
        both(
            "only an answer on old versions, choice 0",
            only_a_late_answer(0),
        ),
        both(
            "only an answer on old versions, choice 1",
            only_a_late_answer(1),
        ),
        both(
            "the folder is gone at a listing, then it is there again",
            vec![FolderGone, WatchLost, release(Kind::List), Rest],
        ),
        both(
            "a program writes into a slot each 0.5 s",
            after(
                slot_open(),
                vec![
                    Advance { ms: 299_000 },
                    Settle,
                    Extra(self::Extra::Stream {
                        buffer: 0,
                        at: 1,
                        times: 20,
                    }),
                    Rest,
                ],
            ),
        ),
        both(
            "a second late save before the first one is taken in, one take-in for both",
            after(
                slot_open(),
                vec![
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    TO_THE_LOOK,
                    Extra(self::Extra::Pass { ms: 400 }),
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Rest,
                    Extra(self::Extra::SlotsTakenAtMost(1)),
                ],
            ),
        ),
        both(
            "a save in the page is taken in, then a late save of the same line into a slot",
            after(
                slot_open(),
                vec![
                    open(1),
                    typed(1, TextOp::Edit, 1),
                    save(1),
                    Settle,
                    typed(0, TextOp::Edit, 1),
                    late(0),
                    Rest,
                ],
            ),
        ),
        both(
            "a stop after a take-in made a new line, before its record; then Holon edits that line",
            vec![
                open(0),
                typed(0, TextOp::Add, 0),
                save(0),
                release(Kind::Apply),
                RunUntil(Kind::SaveRecords),
                CRASH,
                holon(HolonOp::Edit, 0),
                Rest,
                Extra(self::Extra::Lines(4)),
            ],
        ),
        both(
            "a start on an older store, and Holon edits the line that it lacks an edit of",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
                Crash { back: 1 },
                holon(HolonOp::Edit, 0),
                Rest,
            ],
        ),
        (
            "the user empties a page whose saved base is no page",
            Start::BaseNoPage,
            vec![
                AtOnce,
                open(0),
                Extra(self::Extra::Text {
                    buffer: 0,
                    lines: "",
                }),
                save(0),
                Extra(self::Extra::AcceptEmpty),
                Rest,
                Extra(self::Extra::Lines(0)),
            ],
            Want::Nothing,
        ),
        both(
            "a line of an old buffer has no id and the text that Holon replaced, and goes into the slot",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                typed(0, TextOp::StripId, 0),
                late(0),
                Rest,
                Extra(self::Extra::Lines(3)),
            ],
        ),
        both(
            "a line without an id with the text of a line that is still there goes into the slot",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                Extra(self::Extra::Text {
                    buffer: 0,
                    lines: "- w1 <<l1>>\n  - w2 <<l2>>\n- w1\n",
                }),
                late(0),
                Rest,
                Extra(self::Extra::Lines(4)),
            ],
        ),
        both(
            "Holon sets a value that the file shows in part while the user deletes its line",
            vec![
                open(0),
                holon(HolonOp::SetPart, 1),
                typed(0, TextOp::Delete, 1),
                save(0),
                Rest,
            ],
        ),
        both(
            "the store goes back over a slot text, and it has the last sync still",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Settle,
                typed(0, TextOp::Edit, 1),
                late(0),
                Advance { ms: 2_500 },
                RunUntil(Kind::Change),
                Crash { back: 1 },
                Rest,
            ],
        ),
        (
            "a child under a pasted line",
            Start::PageOnly,
            vec![
                open(2),
                typed(2, TextOp::Paste, 0),
                typed(2, TextOp::AddChild, 2),
                save(2),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a program that did not read a word saves over it in a slot before any read of the slot",
            Start::Both,
            vec![
                open(2),
                open(1),
                holon(HolonOp::Edit, 0),
                Settle,
                typed(2, TextOp::Edit, 1),
                typed(1, TextOp::Delete, 0),
                late(2),
                late(1),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "the first write of a page waits for ten minutes, an edit in Holon, and a stop",
            Start::PageOnly,
            vec![
                AtOnce,
                Advance { ms: 600_100 },
                holon(HolonOp::Edit, 0),
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                Stop,
                Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a save of the records ends late, and Holon deletes a line and brings it back",
            vec![
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::Late,
                },
                holon(HolonOp::Delete, 0),
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                holon(HolonOp::BringBack, 0),
                holon(HolonOp::Edit, 1),
                Lose { at: 0 },
                CutSlots,
                Rest,
            ],
        ),
        (
            "a page is emptied and written again beside a deletion in Holon, and its first text is not read",
            Start::Upgraded,
            vec![
                open(2),
                holon(HolonOp::Delete, 0),
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                Maybe(&ReleaseKind {
                    kind: Kind::List,
                    fault: Fault::Before,
                }),
                CutSlots,
                Rest,
            ],
            Want::Nothing,
        ),
        both(
            "an old buffer is saved over a line that Holon made, deletes and brings back",
            vec![
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Before,
                },
                holon(HolonOp::AddAfter, 0),
                open(1),
                RunUntil(Kind::LookAtSlot),
                holon(HolonOp::Delete, 6),
                save(1),
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
        ),
        both(
            "a program that did not read a word saves over it in a slot after a read of the slot",
            vec![
                open(2),
                open(1),
                holon(HolonOp::Edit, 0),
                Settle,
                typed(2, TextOp::Edit, 1),
                typed(1, TextOp::Delete, 0),
                late(2),
                Action::Pass { ms: 400_000 },
                Extra(super::fault_cases::Extra::SlotWordsRead),
                late(1),
                Rest,
                Extra(super::fault_cases::Extra::Lines(3)),
            ],
        ),
        (
            "the first listing of a page takes nine minutes, an edit in Holon, and a stop",
            Start::PageOnly,
            vec![
                AtOnce,
                Advance { ms: 540_000 },
                holon(HolonOp::Edit, 0),
                Release {
                    at: 0,
                    fault: Fault::None,
                },
                RunUntil(Kind::FreeSlot),
                Stop,
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a buffer that has a line of Holon deletes it while Holon edits it",
            Start::Both,
            vec![
                holon(HolonOp::AddAfter, 0),
                Rest,
                open(1),
                holon(HolonOp::Edit, 1),
                typed(1, TextOp::Delete, 1),
                save(1),
                Rest,
            ],
            Want::Has("PutBack", |n| n.what == What::PutBack),
        ),
        both(
            "an old buffer takes a deleted line back, and each call ends well",
            vec![open(2), holon(HolonOp::Delete, 0), Rest, save(2), Rest],
        ),
        (
            "a buffer from before a value shown in part saves over it",
            Start::Both,
            vec![
                Extra(super::fault_cases::Extra::OnlyOutline),
                open(2),
                holon(HolonOp::SetPart, 0),
                Rest,
                save(2),
                Rest,
                Extra(super::fault_cases::Extra::ShownInPart(0)),
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        both(
            "a program saves a page without lines as a file without any text",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Delete, 0),
                Settle,
                open(0),
                Extra(super::fault_cases::Extra::Blank { buffer: 0 }),
                save(0),
                Extra(super::fault_cases::Extra::AcceptEmpty),
                Rest,
                Extra(super::fault_cases::Extra::TitleIs("page")),
                Extra(super::fault_cases::Extra::Lines(0)),
            ],
        ),
        both(
            "a program saves a page without lines with a new title",
            vec![
                holon(HolonOp::Delete, 0),
                holon(HolonOp::Delete, 0),
                Settle,
                open(0),
                typed(0, TextOp::Title, 0),
                save(0),
                Settle,
                Extra(super::fault_cases::Extra::NoQuestion),
                Rest,
                Extra(super::fault_cases::Extra::Lines(0)),
            ],
        ),
        (
            "an old text goes into a slot whose old text is broken, beside a value of Holon",
            Start::FileOnly,
            vec![
                open(2),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::SetShown, 0),
                open(0),
                typed(2, TextOp::Garble, 0),
                save(2),
                Rest,
                late(0),
                Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a slot has news, and the store goes back to between the slot and the page",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Settle,
                typed(0, TextOp::Edit, 1),
                late(0),
                Action::Pass { ms: 310_000 },
                holon(HolonOp::Edit, 2),
                Settle,
                typed(0, TextOp::Append, 1),
                late(0),
                Crash { back: 1 },
                Rest,
            ],
        ),
        (
            "a changed line without an id beside a line of the store, before the first take-in",
            Start::IdlessNoBase,
            vec![
                AtOnce,
                open(0),
                typed(0, TextOp::Edit, 1),
                holon(HolonOp::Edit, 2),
                save(0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer is saved again after a write of Holon that did not land",
            Start::BaseNotKnown,
            vec![
                open(0),
                CRASH,
                Rest,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Before,
                },
                save(0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an old buffer saves over a write of Holon whose end hangs",
            Start::BaseNotKnown,
            vec![
                open(0),
                CRASH,
                Rest,
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::Change,
                    fault: Fault::Hang,
                },
                save(0),
                Rest,
            ],
            Want::Nothing,
        ),
        both(
            "a program saves another text right after the answer to a refused one",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Action::Settle,
                open(1),
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
            ],
        ),
        both(
            "a program deletes the page and makes it with another title",
            vec![
                open(0),
                typed(0, TextOp::Title, 0),
                Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                Rest,
                Extra(super::fault_cases::Extra::TitleIs("page w4")),
            ],
        ),
        both(
            "Holon and an old buffer in a slot set the title, a rest between them",
            vec![
                Extra(self::Extra::OnlyOutline),
                open(0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Title, 0),
                Rest,
                typed(0, TextOp::Title, 0),
                late(0),
                Rest,
                Extra(self::Extra::TitleIs("page w5 w6")),
            ],
        ),
        both(
            "Holon and an old buffer in a slot set the title that is a property, a rest between them",
            vec![
                Extra(self::Extra::OnlyOrg),
                open(0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Title, 0),
                Rest,
                typed(0, TextOp::Title, 0),
                late(0),
                Rest,
                Extra(self::Extra::TitleIs("page w5")),
                Extra(self::Extra::OneCopy("w6")),
                Extra(self::Extra::WordKept("w6")),
            ],
        ),
        both(
            "an old buffer alone sets the title in a slot",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                typed(0, TextOp::Title, 0),
                late(0),
                Rest,
                Extra(self::Extra::TitleIs("page w5")),
            ],
        ),
        both(
            "an old buffer saves over a write of Holon that a stop cut off, before a read of it",
            vec![
                open(1),
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::AddAfter, 3),
                Stop,
                save(1),
                Rest,
            ],
        ),
        both(
            "a line cut after a stop beside a move in Holon goes (case 38 without the way back)",
            vec![
                Rest,
                Action::Holon {
                    op: HolonOp::Move,
                    at: 2,
                    other: 1,
                },
                Extra(self::Extra::RememberLines),
                RunUntil(Kind::Change),
                RunUntil(Kind::SaveRecords),
                CRASH,
                open(0),
                typed(0, TextOp::Delete, 1),
                save(0),
                Rest,
                Extra(self::Extra::LineGone("w2")),
            ],
        ),
        both(
            "a line cut after a stop beside a move in Holon is put back while its take-in runs (case 38)",
            vec![
                Rest,
                Action::Holon {
                    op: HolonOp::Move,
                    at: 2,
                    other: 1,
                },
                Extra(self::Extra::RememberLines),
                RunUntil(Kind::Change),
                RunUntil(Kind::SaveRecords),
                CRASH,
                open(0),
                typed(0, TextOp::Delete, 1),
                save(0),
                RunUntil(Kind::View),
                Action::Undo { buffer: 0 },
                save(0),
                Rest,
                Extra(self::Extra::LinesStand),
                Extra(self::Extra::ParentsStand),
                Extra(self::Extra::Lines(3)),
            ],
        ),
        (
            "an old buffer with an id two times is saved over a value that is shown whole",
            Start::FileOnly,
            vec![
                open(2),
                typed(2, TextOp::Paste, 0),
                holon(HolonOp::SetShown, 0),
                Rest,
                save(2),
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a page is cut in a letter, and nobody saves after that",
            Start::FileOnly,
            vec![
                holon(HolonOp::EditBad, 0),
                open(0),
                typed(0, TextOp::Edit, 1),
                open(1),
                Action::CutSlots,
                Rest,
                save(1),
                Settle,
                Advance { ms: 20_000 },
                Settle,
            ],
            Want::Nothing,
        ),
        both(
            "an old buffer saves over a write of Holon that a stop cut off after it landed",
            vec![
                open(1),
                Odd(super::case::Odd::PageOpen),
                holon(HolonOp::AddAfter, 3),
                Stop,
                holon(HolonOp::EditBad, 0),
                Maybe(&RunUntil(Kind::Change)),
                save(1),
                Rest,
            ],
        ),
        (
            "a second name on the file that came off, a crash, a good look and then one that hangs",
            Start::FileOnly,
            vec![
                Odd(super::case::Odd::SecondName),
                CRASH,
                Release {
                    at: 1,
                    fault: Fault::None,
                },
                Advance { ms: 1_100 },
                ReleaseKind {
                    kind: Kind::LookAtSlot,
                    fault: Fault::Hang,
                },
            ],
            Want::Nothing,
        ),
        both(
            "a text put aside is saved again, and a crash and another text come after it",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Stop,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Action::Settle,
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                open(2),
                save(2),
                holon(HolonOp::Edit, 0),
                CRASH,
                typed(2, TextOp::Edit, 0),
                late(2),
                Rest,
            ],
        ),
        both(
            "a buffer that read a page cut in a letter saves late into a slot, after the answer to rewrite the page",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                typed(0, TextOp::Edit, 1),
                late(0),
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Hang,
                },
                holon(HolonOp::Edit, 2),
                Action::CutSlots,
                save(0),
                open(2),
                Rest,
                typed(2, TextOp::Paste, 2),
                open(0),
                late(2),
            ],
        ),
        (
            "an answer rewrites the page after a stop, an old buffer saves the text of the last sync",
            Start::PageOnly,
            vec![
                open(0),
                CutSlots,
                save(0),
                open(0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::Edit, 5),
                Stop,
                Settle,
                open(1),
                FIRST_ANSWER,
                save(0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an answer rewrites the page, a new buffer saves the text of the last sync",
            Start::FileOnly,
            vec![
                open(0),
                CutSlots,
                save(0),
                holon(HolonOp::Edit, 0),
                Settle,
                FIRST_ANSWER,
                open(2),
                save(2),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "an answer rewrites the page over a typed word, and the same text is saved again",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Stop,
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Action::Settle,
                FIRST_ANSWER,
                open(2),
                save(2),
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        both(
            "an old text in a slot, a stop, and other rows are damaged",
            slot_text_and_a_stop(Some(DamageRows(3)), false),
        ),
        (
            "an old text in a slot, a stop, and the row of the slot is damaged",
            Start::Both,
            after(
                slot_text_and_a_stop(Some(Extra(self::Extra::CutSlotRow { buffer: 0 })), false),
                vec![
                    Extra(self::Extra::WordKept("w2")),
                    Extra(self::Extra::WaitsInSlot("w5")),
                    Advance { ms: 660_000 },
                    Rest,
                    Extra(self::Extra::WaitsInSlot("w5")),
                ],
            ),
            Want::Stays("TextWaitsInSlot", |n| {
                matches!(n.what, What::TextWaitsInSlot(_))
            }),
        ),
        both(
            "a text in a slot, and the read of its take-in fails",
            slot_text_held(vec![
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Before,
                },
                release(Kind::View),
            ]),
        ),
        both(
            "a text in a slot, and the read of its take-in hangs",
            slot_text_held(vec![
                Advance { ms: 600_100 },
                ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::Hang,
                },
                Advance { ms: 11_000 },
            ]),
        ),
        both(
            "a text in a slot of a page that is damaged",
            slot_text_held(vec![
                DamagePage {
                    at: 0,
                    lines_gone: false,
                },
                Pass { ms: 8_000 },
            ]),
        ),
        both(
            "an old text in a slot, a stop, and the rows are whole",
            slot_text_and_a_stop(None, false),
        ),
        both(
            "an old text in a slot, a stop, and the page gets a new word",
            after(
                after(
                    vec![Extra(self::Extra::RememberLines)],
                    slot_text_and_a_stop(None, true),
                ),
                vec![
                    Extra(self::Extra::TextIs {
                        from: "w2",
                        to: "w7",
                    }),
                    Extra(self::Extra::WordKept("w5")),
                ],
            ),
        ),
        (
            "a value that the file does not show comes in beside a shown one of the user, after a Follow that failed",
            Start::Both,
            vec![
                holon(HolonOp::SetShown, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                ReleaseKind {
                    kind: Kind::Follow,
                    fault: Fault::Before,
                },
                Undo { buffer: 0 },
                typed(0, TextOp::SetShown, 4),
                save(0),
                holon(HolonOp::SetUnseen, 7),
                Rest,
                Extra(self::Extra::ShownInPart(0)),
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "a value that the file does not show comes in beside a shown one of the user",
            Start::Both,
            vec![
                open(0),
                typed(0, TextOp::SetShown, 1),
                save(0),
                holon(HolonOp::SetUnseen, 1),
                Settle,
                Extra(self::Extra::ShownInPart(0)),
                Rest,
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the user accepts a page that a program emptied, then the slot gets the text cut in a letter",
            Start::FileOnly,
            vec![
                open(2),
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                // The question comes after the listing.
                Maybe(&NO_LIST),
                Maybe(&NO_LIST),
                Action::CutSlots,
                FIRST_ANSWER,
                Maybe(&NO_LIST),
                Rest,
                Extra(self::Extra::Lines(0)),
                Extra(self::Extra::WordKept("w1")),
                Extra(self::Extra::WordKept("w2")),
                Extra(self::Extra::WordKept("w3")),
            ],
            Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "the user accepts a page that a program emptied, then the slot gets the whole text",
            Start::FileOnly,
            vec![
                open(2),
                Save {
                    buffer: 2,
                    how: SaveHow::EmptyThenWrite,
                },
                // The question comes after the listing.
                Maybe(&NO_LIST),
                Maybe(&NO_LIST),
                FIRST_ANSWER,
                Maybe(&NO_LIST),
                Rest,
                Extra(self::Extra::Lines(3)),
            ],
            Want::Nothing,
        ),
        (
            "a changed copy of a line above it in the page, beside an edit of Holon at the line",
            Start::Both,
            vec![
                open(2),
                Extra(self::Extra::RememberLines),
                holon(HolonOp::Edit, 2),
                typed(2, TextOp::Paste, 2),
                save(2),
                Rest,
                Extra(self::Extra::TextIs {
                    from: "w3",
                    to: "w4",
                }),
                Extra(self::Extra::WordKept("w5")),
                Extra(self::Extra::Lines(4)),
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        both(
            "two lines with one id and none has the known text: the first one holds it",
            vec![
                open(0),
                Extra(self::Extra::RememberLines),
                Extra(self::Extra::Text {
                    buffer: 0,
                    lines: "- A <<l1>>\n- B <<l1>>\n",
                }),
                save(0),
                Rest,
                Extra(self::Extra::TextIs {
                    from: "w1",
                    to: "A",
                }),
                Extra(self::Extra::Lines(2)),
            ],
        ),
        (
            "a buffer that read the whole page saves a pasted line late into a slot",
            Start::Both,
            vec![
                open(2),
                holon(HolonOp::Edit, 2),
                Rest,
                typed(2, TextOp::Paste, 2),
                late(2),
                Rest,
            ],
            Want::Lacks("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. })),
        ),
        (
            "an old buffer saves over a recorded write and over one that a stop cut off",
            Start::FileOnly,
            vec![
                holon(HolonOp::SetShown, 0),
                open(2),
                holon(HolonOp::Edit, 1),
                Rest,
                holon(HolonOp::AddAfter, 0),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::Hang,
                },
                Stop,
                holon(HolonOp::Edit, 1),
                save(2),
                Rest,
                Extra(self::Extra::WordKept("w6")),
            ],
            Want::Nothing,
        ),
        (
            "an old buffer with an id two times replaces a value shown in part",
            Start::FileOnly,
            vec![
                open(2),
                typed(2, TextOp::Paste, 0),
                holon(HolonOp::SetPart, 0),
                Rest,
                save(2),
            ],
            Want::Nothing,
        ),
        (
            "a page is cut in a letter, then a late save goes into a slot",
            Start::FileOnly,
            vec![
                holon(HolonOp::EditBad, 0),
                open(0),
                typed(0, TextOp::Edit, 1),
                open(1),
                Action::CutSlots,
                Rest,
                save(1),
                late(0),
            ],
            Want::Nothing,
        ),
        both(
            "Holon and an old buffer in a slot edit one line, a rest between them",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Rest,
                typed(0, TextOp::Edit, 0),
                late(0),
                Rest,
            ],
        ),
        both(
            "the first Apply of a text with a line without an id ends well",
            vec![
                AtOnce,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                release(Kind::Apply),
                Rest,
            ],
        ),
        both(
            "one damaged row of the records, then a start that finds it repaired",
            vec![
                Action::DamageRows(1),
                CRASH,
                Rest,
                holon(HolonOp::Edit, 0),
                Rest,
                Action::DamageRows(0),
                CRASH,
                Rest,
            ],
        ),
        both(
            "three damaged rows of the records, two with one reason, then a stop",
            vec![
                Action::DamageRows(3),
                Stop,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
                Stop,
                Rest,
            ],
        ),
        (
            "damaged rows beside damaged notes",
            Start::NotesLost,
            vec![holon(HolonOp::Edit, 0), Rest, CRASH, Rest],
            Want::Nothing,
        ),
        both(
            "a program saves a refused text again right after the answer",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Never,
                },
                Action::Settle,
                open(1),
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                save(0),
                Rest,
            ],
        ),
        (
            "a title goes into a slot, and another program deletes the page and makes it again",
            Start::FileOnly,
            vec![
                open(0),
                typed(0, TextOp::Title, 0),
                holon(HolonOp::EditBad, 0),
                Rest,
                late(0),
                open(2),
                Save {
                    buffer: 2,
                    how: SaveHow::DeleteCreate,
                },
                Rest,
            ],
            Want::Nothing,
        ),
        both(
            "the first Apply of a text with a line without an id fails",
            vec![
                AtOnce,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                Rest,
            ],
        ),
        both(
            "a buffer from before a value shown in part is saved again",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                ReleaseKind {
                    kind: Kind::Read,
                    fault: Fault::Before,
                },
                Rest,
                holon(HolonOp::SetPart, 2),
                Rest,
                save(0),
                Rest,
            ],
        ),
        both(
            "an old buffer takes a deleted line back, and the first Apply fails",
            vec![
                open(2),
                holon(HolonOp::Delete, 0),
                Rest,
                save(2),
                ReleaseKind {
                    kind: Kind::Apply,
                    fault: Fault::Before,
                },
                Rest,
            ],
        ),
        both(
            "Holon sets a value that the file shows in part below a bad line, and the user deletes both",
            vec![
                open(1),
                typed(1, TextOp::Delete, 0),
                holon(HolonOp::EditBad, 0),
                holon(HolonOp::SetPart, 7),
                save(1),
                Rest,
            ],
        ),
        (
            "a start with a base that cannot be read, and Holon edits a line",
            Start::BaseNotKnown,
            vec![AtOnce, holon(HolonOp::Edit, 0), Rest],
            Want::Nothing,
        ),
        both(
            "two edits in Holon one after the other, with few slots",
            vec![
                holon(HolonOp::Edit, 0),
                Settle,
                holon(HolonOp::Edit, 0),
                within(500, Settle),
                Rest,
            ],
        ),
        both(
            "Holon edits a line between the reads of a write",
            vec![
                holon(HolonOp::Edit, 0),
                release(Kind::View),
                holon(HolonOp::AddAfter, 1),
                Rest,
            ],
        ),
        both(
            "Holon edits a line between the two views of a take-in with a new line",
            between_the_views(TextOp::Append, HolonOp::Edit),
        ),
        both(
            "both edit one line, Holon between the two views of a take-in with a new line",
            between_the_views(TextOp::Edit, HolonOp::Edit),
        ),
        both(
            "Holon deletes a line between the two views of a take-in with a new line",
            between_the_views(TextOp::Append, HolonOp::Delete),
        ),
        both(
            "Holon adds a line between the two views of a take-in with a new line",
            between_the_views(TextOp::Append, HolonOp::AddAfter),
        ),
        (
            "Holon brings a line back between the two views of a take-in without a base",
            Start::IdlessNoBase,
            vec![
                AtOnce,
                holon(HolonOp::Delete, 0),
                release(Kind::View),
                holon(HolonOp::BringBack, 0),
                Rest,
            ],
            Want::Nothing,
        ),
        (
            "a stop in the first take-in, then Holon and a program edit one line",
            Start::FileOnly,
            vec![
                AtOnce,
                release(Kind::Apply),
                release(Kind::Save),
                CRASH,
                holon(HolonOp::Edit, 0),
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                Rest,
            ],
            Want::Nothing,
        ),
        both(
            "two late saves of one line in slots that are looked at half a second apart",
            vec![
                open(0),
                holon(HolonOp::Edit, 0),
                Extra(self::Extra::Pass { ms: 500 }),
                open(1),
                holon(HolonOp::Edit, 0),
                Settle,
                Extra(self::Extra::Pass { ms: 298_000 }),
                typed(0, TextOp::Edit, 1),
                late(0),
                typed(1, TextOp::Edit, 1),
                late(1),
                Rest,
            ],
        ),
        both(
            "Holon deletes a line while the write of its last text hangs",
            vec![
                holon(HolonOp::Edit, 0),
                ReleaseKind {
                    kind: Kind::FreeSlot,
                    fault: Fault::Late,
                },
                Extra(self::Extra::Pass { ms: 15_000 }),
                holon(HolonOp::Delete, 0),
                Extra(self::Extra::Pass { ms: 300_000 }),
                Extra(self::Extra::LateJobStops),
                Rest,
            ],
        ),
        both(
            "Holon makes a word bold while the take-in of another text of the line applies",
            vec![
                Rest,
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                RunUntil(Kind::Apply),
                holon(HolonOp::BoldWord, 0),
                Rest,
                Extra(self::Extra::LineIsOneOf {
                    at: 0,
                    texts: &["*w1*", "w4"],
                }),
            ],
        ),
        both(
            "a program writes an old line list while the end of a write is open",
            vec![
                open(0),
                typed(0, TextOp::Append, 1),
                holon(HolonOp::AddAfter, 0),
                Odd(super::case::Odd::PageOpen),
                release(Kind::Change),
                save(0),
                Rest,
            ],
        ),
        both(
            "Holon deletes a line between the reads of a take-in",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                release(Kind::View),
                holon(HolonOp::Delete, 1),
                Rest,
            ],
        ),
        both(
            "a stop before the rows of a take-in are followed",
            vec![
                holon(HolonOp::SetShown, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                RunUntil(Kind::Follow),
                CRASH,
                Rest,
                Extra(self::Extra::RowsFollowed),
            ],
        ),
        both(
            "a program saves the same text again before the rows of its take-in are followed",
            vec![
                holon(HolonOp::SetShown, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                RunUntil(Kind::Apply),
                release(Kind::Apply),
                save(0),
                Rest,
            ],
        ),
        both(
            "the rows of a take-in are followed",
            vec![
                holon(HolonOp::SetShown, 0),
                Rest,
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                Rest,
            ],
        ),
    ];

    let lines = |n| Extra(self::Extra::Lines(n));
    cases.push((
        "a page without lines and without a file at the start",
        Start::PageOnly,
        vec![AtOnce, holon(HolonOp::Delete, 0), Rest, lines(0)],
        Want::Nothing,
    ));
    cases.push(both(
        "a program writes into a slot, and a write of Holon runs at each look at it",
        after(
            slot_open(),
            vec![
                typed(0, TextOp::Edit, 1),
                late(0),
                TO_THE_LOOK,
                Extra(self::Extra::Pass { ms: 0 }),
                Extra(self::Extra::StreamBesideWrites {
                    buffer: 0,
                    at: 1,
                    seconds: 8,
                }),
                Rest,
            ],
        ),
    ));
    let old_list = |name, how| {
        both(
            name,
            vec![
                open(0),
                typed(0, TextOp::Append, 0),
                holon(HolonOp::Edit, 0),
                holon(HolonOp::AddAfter, 0),
                Odd(super::case::Odd::PageOpen),
                release(Kind::Change),
                Save { buffer: 0, how },
                Rest,
            ],
        )
    };
    cases.push(old_list(
        "both edit a line, the new text cannot be read back, then an old line list",
        SaveHow::InPlace,
    ));
    cases.push(old_list(
        "both edit a line, the new text cannot be read back, then another file with an old line list",
        SaveHow::Rename,
    ));
    let delete = || [open(1), typed(1, TextOp::Delete, 1), save(1)];
    let mut slot_first = slot_open();
    slot_first.extend([
        typed(0, TextOp::Edit, 1),
        late(0),
        TO_THE_LOOK,
        release(Kind::LookAtSlot),
    ]);
    slot_first.extend(delete());
    slot_first.extend([Rest, lines(3)]);
    cases.push(both(
        "a slot edits a line, then a program deletes it in the page",
        slot_first,
    ));
    let mut page_first = slot_open();
    page_first.extend(delete());
    page_first.extend([Settle, typed(0, TextOp::Edit, 1), late(0), Rest, lines(3)]);
    cases.push(both(
        "a program deletes a line in the page, then a slot edits it",
        page_first,
    ));

    cases.extend(hidden_values_come_back());
    cases.extend(hidden_values_that_nobody_has());
    cases.extend(store_not_saved());
    cases.extend(older_stores());
    cases.extend(older_lines_and_the_base());
    cases.extend(first_take_ins_at_their_limit());
    cases.extend(stops_in_a_take_in());
    cases.extend(equal_lines());
    cases.extend(same_text_of_holon());
    cases.extend(moved_sections());
    cases.extend(one_id_two_times());
    cases.extend(one_line_deleted_on_both_sides());
    cases.extend(saves_into_a_slot_that_goes());
    cases.extend(shown_in_part_cases());
    cases.extend(stops_before_the_exchange());
    cases.extend(saves_under_the_append());

    let mut typing = vec![
        holon(HolonOp::AddAfter, 1),
        holon(HolonOp::AddAfter, 2),
        Rest,
        open(0),
    ];
    typing.extend((0..4).map(|line| typed(0, TextOp::Edit, line)));
    typing.push(save(0));
    typing.extend((0..4).map(|at| Extra(self::Extra::EditDuringApply { at })));
    typing.push(Rest);
    cases.push(both(
        "Holon edits at each of four changes of a take-in",
        typing,
    ));

    cases.extend(vault_gone());
    cases.extend(damaged_page());
    cases.extend(damaged_page_rests());
    cases.extend(answers_and_refusals());
    cases.extend(notes_that_the_user_closes());
    cases.extend(a_slot_goes_beside_the_save_of_its_row());
    cases.extend(calls_that_end_late());
    cases.extend(listings_that_repair());
    cases.extend(waits_that_a_listing_ends());
    cases.extend(stops_that_cannot_write());
    cases.push((
        "a slot edits a line, and the page deletes the line above it with it",
        Start::Both,
        after(
            slot_open(),
            vec![
                typed(0, TextOp::Edit, 1),
                Action::Late { buffer: 0 },
                Action::Advance { ms: 600_100 },
                Action::RunUntil(Kind::ReadSlot),
                open(0),
                typed(0, TextOp::Delete, 0),
                save(0),
                Action::ReleaseKind {
                    kind: Kind::ReadSlot,
                    fault: Fault::None,
                },
                Action::Rest,
            ],
        ),
        Want::Has("PutBack", |n| n.what == What::PutBack),
    ));
    cases.push(both(
        "a damaged page before its first take-in, and Holon sets a value",
        vec![
            Action::AtOnce,
            Action::DamagePage {
                at: 0,
                lines_gone: false,
            },
            Action::Extra(self::Extra::Pass { ms: 1_000 }),
            holon(HolonOp::SetShown, 0),
            Action::Rest,
        ],
    ));
    cases.push(both(
        "a file without a record names a damaged page, and Holon makes another page",
        vec![
            Action::AtOnce,
            Action::DamagePage {
                at: 1,
                lines_gone: false,
            },
            Action::Extra(self::Extra::SecondPage),
            Action::Extra(self::Extra::Pass { ms: 20_000 }),
            Action::Extra(self::Extra::ToldDamaged),
            Action::Extra(self::Extra::FilesOf {
                page: "p1",
                files: 1,
            }),
            Action::Extra(self::Extra::FilesOf {
                page: "p2",
                files: 1,
            }),
            Action::Rest,
            Action::Extra(self::Extra::FilesOf {
                page: "p1",
                files: 1,
            }),
            Action::Extra(self::Extra::Lines(3)),
        ],
    ));
    cases.extend(stopped_writes_and_broken_slots());
    cases.extend(deleted_after_a_start());
    cases.extend(slot_writes_that_save_no_line());
    cases.push((
        "a take-in reads a text that the store has already, with a shown value of Holon (all4)",
        Start::FileOnly,
        vec![
            holon(HolonOp::SetShown, 0),
            Action::ReleaseKind {
                kind: Kind::Change,
                fault: Fault::After,
            },
            Action::DamagePage {
                at: 0,
                lines_gone: false,
            },
            Action::CutSlots,
            open(2),
            Action::Maybe(&NO_LIST_YET),
            save(2),
            Action::Rest,
        ],
        Want::Nothing,
    ));

    let edits = |n| (0..n).flat_map(|_| [holon(HolonOp::Edit, 0), Settle]);
    let mut stop = Vec::from_iter(edits(31));
    stop.extend([holon(HolonOp::Edit, 1), within(500, Stop), Rest]);
    cases.push(both(
        "a stop right after an edit in Holon, with 31 slots",
        stop,
    ));

    let mut many = vec![open(0), Advance { ms: 20_000 }, Settle];
    // Each file comes off at a time of its own.
    many.extend((0..62).flat_map(|_| {
        [
            holon(HolonOp::Edit, 0),
            Settle,
            Extra(self::Extra::Pass { ms: 10 }),
        ]
    }));
    many.extend([
        Advance { ms: 2_000 },
        Settle,
        Extra(self::Extra::HoldsFile { buffer: 0 }),
        typed(0, TextOp::Edit, 1),
        late(0),
        Rest,
    ]);
    cases.extend([
        both(
            "a program reads a page cut behind its last letter, another one repairs it, and the first saves late into the slot",
            vec![
                open(0), typed(0, TextOp::Edit, 0), Action::CutSlots, save(0), open(1), save(0), Rest,
                holon(HolonOp::Edit, 2), Rest, typed(1, TextOp::Edit, 1), late(1), Rest,
            ],
        ),
        both(
            "a program reads a page cut in its last line, another one repairs it, and the first saves late into the slot",
            vec![
                Extra(self::Extra::OnlyOutline),
                open(0), typed(0, TextOp::Edit, 0), Action::CutSlots, save(0), open(1), Action::CutSlots, save(1), open(2), save(0), Rest,
                holon(HolonOp::Edit, 2), Rest, late(2), Rest,
            ],
        ),
    ]);
    // The line without an id stands behind a line that Holon moved before the
    // first take-in: it stays one line.
    let under = || holon(HolonOp::MoveUnder, 0);
    let behind = || Action::Holon {
        op: HolonOp::Move,
        at: 0,
        other: 2,
    };
    for (name, start, steps) in [
        (
            "Holon moves the line before a line without its id under it",
            Start::Idless,
            vec![under()],
        ),
        (
            "Holon moves the line before a line without its id under it, no base",
            Start::IdlessNoBase,
            vec![under()],
        ),
        (
            "Holon moves the line before a line without its id behind it, no base",
            Start::IdlessNoBase,
            vec![behind()],
        ),
        (
            "Holon moves the line before a line without its id and edits it",
            Start::Idless,
            vec![behind(), holon(HolonOp::Edit, 1)],
        ),
        (
            "Holon moves the line before a line without its id and edits it, no base",
            Start::IdlessNoBase,
            vec![behind(), holon(HolonOp::Edit, 1)],
        ),
        (
            "Holon moves the line before a line without its id, a program deletes the moved one",
            Start::Idless,
            vec![behind(), open(0), typed(0, TextOp::Delete, 0), save(0)],
        ),
        (
            "Holon moves the line before a line without its id, a program edits the moved one",
            Start::Idless,
            vec![behind(), open(0), typed(0, TextOp::Edit, 0), save(0)],
        ),
    ] {
        cases.push((
            name,
            start,
            after(after(vec![Action::AtOnce], steps), vec![Rest]),
            Want::Nothing,
        ));
    }
    cases.extend(random_reds());
    cases.extend(page_saved_after_two_slots());
    cases.extend(last_save_has_the_synced_word());
    cases.extend(slot_beside_a_cut_page());
    cases.extend(rows_of_a_refused_take_in());
    cases.extend(deleted_beside_an_open_write());
    cases.extend(pasted_lines_and_open_writes());
    cases.extend(old_windows_and_older_stores());
    cases.extend(an_earlier_slot_without_the_id_and_a_repaired_page());
    cases.extend(a_garbled_save_between_two_late_halves());
    cases.extend(a_new_line_and_a_crash());
    cases.extend(writes_past_the_limit());
    cases.extend(a_mark_of_a_new_file_that_landed_with_a_failure());
    cases.extend(a_cut_file_at_the_path_of_a_page_that_is_back());
    cases.extend(a_cut_after_a_take_in_that_did_not_land());
    cases.extend(a_cut_of_a_line_that_only_the_first_try_made());
    cases.extend(the_note_of_a_page_that_lives_stands());
    cases.extend(a_record_that_landed_with_a_failure());
    cases.extend(both_sides_lack_a_page_of_the_older_app());
    cases.extend(a_word_that_the_disk_cut_off());
    cases.extend(deletions_beside_a_saved_mark());
    cases.extend(texts_of_holon_that_the_format_cannot_write());
    cases.extend(saves_after_a_take_in_that_ended_late());
    cases.extend(old_text_of_the_row_in_the_slot());
    cases.extend(old_store_or_old_text());
    cases.extend(known_by_a_slot_or_a_note());
    cases.push(both(
        "62 edits in Holon, then a late save into the file that was the page the longest",
        many,
    ));
    cases.extend(titles_beside_a_refused_text());
    cases.extend(values_that_holon_sets_two_times());
    cases.extend(super::page_deleted::cases());
    cases
}

fn titles_beside_a_refused_text() -> Vec<Example> {
    use Action::Rest;
    let bad = || holon(HolonOp::EditBad, 0);
    vec![
        both(
            "an old buffer takes the title of Holon back beside a refused text",
            vec![
                open(0),
                typed(0, TextOp::Edit, 1),
                save(0),
                Rest,
                holon(HolonOp::Title, 0),
                Rest,
                bad(),
                save(0),
                Rest,
            ],
        ),
        (
            "a buffer from before the title of Holon is saved, then a refused text",
            Start::PageOnly,
            vec![
                holon(HolonOp::Title, 0),
                open(0),
                Rest,
                open(1),
                Action::Save {
                    buffer: 0,
                    how: SaveHow::DeleteCreate,
                },
                holon(HolonOp::Edit, 0),
                bad(),
                Rest,
            ],
            Want::Nothing,
        ),
    ]
}

fn values_that_holon_sets_two_times() -> Vec<Example> {
    let sets = [
        HolonOp::SetPart,
        HolonOp::SetUnseen,
        HolonOp::SetShown,
        HolonOp::SetTask,
    ];
    let over = |end| {
        let first = vec![open(0), typed(0, TextOp::SetShown, 0), save(0)];
        after(first, end)
    };
    let kept = Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. }));
    let mut cases = Vec::from(sets.map(|second| {
        both(
            "Holon replaces its own value that the file does not show, after a take-in of this field",
            over(vec![
                Action::Settle,
                holon(HolonOp::SetUnseen, 0),
                holon(second, 0),
                Action::Rest,
            ]),
        )
    }));
    cases.push((
        "the file goes over a value of Holon that it does not show, and Holon then edits only the text",
        Start::Both,
        over(vec![
            holon(HolonOp::SetUnseen, 0),
            holon(HolonOp::Edit, 0),
            Action::Rest,
        ]),
        kept,
    ));
    // The value stands in no text at the end, so only the list has it.
    let named = Want::Stays("KeptCopy that names the value", |n| {
        matches!(&n.what, What::KeptCopy { lost, .. }
            if lost.iter().any(|l| l.field == SHOWN && l.value == "7"))
    });
    for (name, page_goes, stops) in [
        ("a kept copy names the value that it lacks", false, false),
        (
            "a kept copy names the value that it lacks, also after a stop",
            false,
            true,
        ),
        (
            "a kept copy names the value that it lacks, the page was away",
            true,
            false,
        ),
        (
            "a kept copy names the value that it lacks, the page was away, also after a stop",
            true,
            true,
        ),
    ] {
        let mut steps = vec![
            open(0),
            typed(0, TextOp::SetShown, 1),
            save(0),
            holon(HolonOp::SetUnseen, 1),
        ];
        if page_goes {
            steps.extend([Action::DeletePage, Action::PageBack]);
        }
        steps.extend([Action::Rest, Action::Extra(Extra::ShownInPart(0))]);
        if stops {
            steps.extend([CRASH, Action::Rest]);
        }
        cases.push((name, Start::Both, steps, named));
    }
    for (name, stop) in [
        (
            "a stop after the take-in landed, the records are whole: the copy names the value",
            CRASH,
        ),
        (
            "a stop after the take-in landed, and its mark went with a lost commit",
            Action::CrashOldRecords { commits: 1 },
        ),
    ] {
        let steps = vec![
            open(0),
            typed(0, TextOp::SetShown, 1),
            save(0),
            holon(HolonOp::SetUnseen, 1),
            Action::RunUntil(Kind::Apply),
            release(Kind::Apply),
            Action::RunUntil(Kind::SaveRecords),
            stop,
            Action::Rest,
        ];
        cases.push((name, Start::Both, steps, named));
    }
    cases
}

/// The end of the page is cut three times: its line break and both signs behind
/// the id. The program then has a line with a half id in its text.
fn texts_of_holon_that_the_format_cannot_write() -> Vec<Example> {
    use Action::*;
    // Each edit of Holon moves the turn of the person who helps.
    let half_id = |name, edits, never| {
        let mut steps = vec![Extra(self::Extra::OnlyOutline)];
        if never {
            let fault = Fault::Never;
            steps.extend([open(0), typed(0, TextOp::Edit, 0), save(0)]);
            steps.push(ReleaseKind {
                kind: Kind::Apply,
                fault,
            });
        }
        steps.extend(vec![holon(HolonOp::Edit, 0); edits]);
        steps.push(Settle);
        for _ in 0..3 {
            steps.extend([open(0), CutSlots, save(0), Settle]);
        }
        steps.extend([Extra(self::Extra::CutAsked), Rest]);
        both(name, steps)
    };
    let broken = || vec![open(0), typed(0, TextOp::Garble, 0), save(0), Settle];
    let never = ReleaseKind {
        kind: Kind::Apply,
        fault: Fault::Never,
    };
    vec![
        half_id("a half id becomes text of a line, turn 1", 1, false),
        half_id("a half id becomes text of a line, turn 2", 2, false),
        half_id("a half id becomes text of a line, turn 3", 3, false),
        half_id(
            "a half id becomes text after a refused take-in, turn 1",
            1,
            true,
        ),
        half_id(
            "a half id becomes text after a refused take-in, turn 2",
            2,
            true,
        ),
        half_id(
            "a half id becomes text after a refused take-in, turn 3",
            3,
            true,
        ),
        both(
            "Holon has a line that the format cannot write",
            vec![
                holon(HolonOp::EditBad, 0),
                Settle,
                Extra(self::Extra::NoQuestion),
                Rest,
            ],
        ),
        both(
            "Holon has a line that the format cannot write after a refused take-in",
            vec![
                open(0),
                typed(0, TextOp::Edit, 0),
                save(0),
                never,
                holon(HolonOp::EditBad, 1),
                Rest,
            ],
        ),
        both(
            "a page cut in a letter has its question",
            vec![
                open(0),
                CutSlots,
                save(0),
                Settle,
                Extra(self::Extra::CutAsked),
                Rest,
            ],
        ),
        both(
            "an answer without an effect is seen",
            after(broken(), vec![Extra(self::Extra::AnswerInVain), Rest]),
        ),
    ]
}

/// A take-in saves its mark, its Apply lands, and the process ends before the
/// record is saved. Holon then deletes a line of the text.
fn deletions_beside_a_saved_mark() -> Vec<Example> {
    use Action::*;
    let release = |at| Release {
        at,
        fault: Fault::None,
    };
    let landed = || {
        vec![
            RunUntil(Kind::Apply),
            ReleaseKind {
                kind: Kind::Apply,
                fault: Fault::None,
            },
            RunUntil(Kind::Save),
        ]
    };
    let stop = Crash { back: 0 };
    let delete = |at| holon(HolonOp::Delete, at);
    let excuses = |line, wanted| Extra(self::Extra::MarkExcuses(line, wanted));
    let edited = || vec![open(0), typed(0, TextOp::Edit, 0), save(0)];
    let no_page = |name, steps| (name, Start::BaseNoPage, steps, Want::Nothing);
    vec![
        no_page(
            "Holon deletes a line of a marked text after a stop, and the old text is no page",
            vec![
                AtOnce,
                Extra(self::Extra::OnlyOrg),
                release(0),
                release(1),
                ReleaseKind {
                    kind: Kind::Save,
                    fault: Fault::Before,
                },
                stop.clone(),
                delete(0),
                excuses("l1", true),
                Rest,
            ],
        ),
        no_page(
            "Holon deletes a line after a stop that came before the mark was saved",
            vec![
                AtOnce,
                Extra(self::Extra::OnlyOrg),
                release(0),
                release(1),
                stop.clone(),
                delete(0),
                excuses("l1", false),
                Rest,
            ],
        ),
        no_page(
            "Holon deletes a line of a marked text after the next take-in",
            vec![
                AtOnce,
                Extra(self::Extra::OnlyOrg),
                release(0),
                release(1),
                RunUntil(Kind::Save),
                stop.clone(),
                Settle,
                delete(0),
                excuses("l1", false),
                Rest,
            ],
        ),
        both(
            "Holon deletes a line of a marked text that the last text has too",
            after(
                after(edited(), landed()),
                vec![stop, delete(1), excuses("l2", false), Rest],
            ),
        ),
    ]
}

/// Two saves in a row are cut: the disk has the first letters of the last word
/// only. The page is damaged, so the question stands.
fn a_word_that_the_disk_cut_off() -> Vec<Example> {
    use Action::*;
    let twice = |first, then| {
        let damage = DamagePage {
            at: 1,
            lines_gone: true,
        };
        let saves = vec![
            first,
            open(0),
            CutSlots,
            save(0),
            open(2),
            CutSlots,
            save(2),
            damage,
        ];
        after(saves, then)
    };
    let answer = Answer {
        at: 0,
        pick: 0,
        agent: false,
        old: false,
    };
    let excused = |why| Extra(self::Extra::Excused("w3", why));
    let kept = Extra(self::Extra::WordKept("w3"));
    vec![
        both(
            "the disk cuts a word off before the first read of the page, and an answer takes the store",
            twice(
                AtOnce,
                vec![Settle, answer.clone(), Rest, excused(Some(Why::Removed))],
            ),
        ),
        both(
            "the disk cuts a word off before the first read of the page, and its program saves the page whole",
            twice(AtOnce, vec![Rest, excused(None), kept.clone()]),
        ),
        both(
            "Holon reads the page cut behind a word, the next cut takes the word, and an answer takes the store",
            vec![
                AtOnce,
                open(0),
                CutSlots,
                save(0),
                Settle,
                open(2),
                CutSlots,
                save(2),
                DamagePage {
                    at: 1,
                    lines_gone: true,
                },
                Settle,
                answer.clone(),
                Rest,
                excused(Some(Why::Removed)),
            ],
        ),
        both(
            "the disk cuts a word off that Holon had read, and an answer takes the store",
            twice(Rest, vec![Settle, answer, Rest, excused(None), kept]),
        ),
    ]
}

/// A crash while the take-in of a new line runs, after its mark was saved. The
/// line comes back with a notice only when the store changed after the record.
fn a_new_line_and_a_crash() -> Vec<Example> {
    let life: fn(&Notice) -> bool = |n| n.what == What::Overruled(Overruled::Life);
    let none = || Want::Lacks("Overruled(Life)", life);
    let told = || Want::Has("Overruled(Life)", life);
    let delete = |at| holon(HolonOp::Delete, at);
    let edit = |at| holon(HolonOp::Edit, at);
    let (apply, saved) = (release(Kind::Apply), release(Kind::Save));
    let mut cases = Vec::new();
    for (op, new) in [(TextOp::Add, 0), (TextOp::Paste, 2)] {
        let name = |typed, pasted| if op == TextOp::Add { typed } else { pasted };
        let line = || vec![open(0), typed(0, op, 0), save(0)];
        let mut case = |name, first: Vec<Action>, then: Vec<Action>, want| {
            let steps = after(first, after(line(), then));
            cases.push((name, Start::Both, after(steps, vec![Action::Rest]), want));
        };
        case(
            name(
                "a crash before the Apply of a typed line",
                "a crash before the Apply of a pasted line",
            ),
            vec![],
            vec![Action::RunUntil(Kind::Apply), CRASH],
            none(),
        );
        case(
            name(
                "a crash after the Apply of a typed line, before the store is saved",
                "a crash after the Apply of a pasted line, before the store is saved",
            ),
            vec![],
            vec![apply.clone(), CRASH],
            none(),
        );
        case(
            name(
                "a crash loses the deletion of a typed line with the line",
                "a crash loses the deletion of a pasted line with the line",
            ),
            vec![],
            vec![apply.clone(), delete(new), CRASH],
            none(),
        );
        case(
            name(
                "Holon's change was in the record before a typed line and a crash",
                "Holon's change was in the record before a pasted line and a crash",
            ),
            vec![edit(1), Action::Settle],
            vec![Action::RunUntil(Kind::Apply), CRASH],
            none(),
        );
        case(
            name(
                "Holon deletes a typed line, and a crash comes after the save",
                "Holon deletes a pasted line, and a crash comes after the save",
            ),
            vec![],
            vec![apply.clone(), delete(new), saved.clone(), CRASH],
            told(),
        );
        case(
            name(
                "Holon deletes a typed line after the crash, before its next take-in",
                "Holon deletes a pasted line after the crash, before its next take-in",
            ),
            vec![],
            vec![apply.clone(), saved.clone(), CRASH, delete(new)],
            told(),
        );
        case(
            name(
                "another line changes and is saved before the crash, a typed line comes in",
                "another line changes and is saved before the crash, a pasted line comes in",
            ),
            vec![],
            vec![Action::RunUntil(Kind::Apply), edit(1), saved.clone(), CRASH],
            Want::Nothing,
        );
        case(
            name(
                "another line changes after the crash, a typed line comes in",
                "another line changes after the crash, a pasted line comes in",
            ),
            vec![],
            vec![Action::RunUntil(Kind::Apply), CRASH, edit(1)],
            Want::Nothing,
        );
    }
    cases
}

/// A program pastes a line with its id, and its take-in fails. Or it adds a
/// line, and an older text of another program lands while the write of the new
/// id is open.
fn old_windows_and_older_stores() -> Vec<Example> {
    let is_copy = |n: &Notice| matches!(n.what, What::KeptCopy { .. });
    // The old text of the slot lacks l2, the last sync of the page has it, and
    // the slot is read before Holon can write its deletion into the page.
    let deleted_line = |window: Vec<Action>| {
        let pass = || Action::Extra(Extra::Pass { ms: 5_000 });
        let first = vec![
            Action::Rest,
            open(0),
            open(1),
            typed(1, TextOp::Delete, 1),
            save(1),
            Action::Rest,
            holon(HolonOp::Edit, 0),
            pass(),
            holon(HolonOp::BringBack, 0),
            pass(),
            holon(HolonOp::Delete, 1),
            Action::ReleaseKind {
                kind: Kind::Change,
                fault: Fault::Before,
            },
        ];
        after(first, after(window, vec![late(0), Action::Rest]))
    };
    let older_with = |op, at| {
        vec![
            Action::Rest,
            holon(op, at),
            Action::Rest,
            open(0),
            typed(0, TextOp::Edit, 0),
            save(0),
            Action::Crash { back: 1 },
            Action::Rest,
        ]
    };
    let mut cases = Vec::new();
    for (name, window) in [
        (
            "an old window types over a line that Holon deletes, and saves into a slot",
            vec![typed(0, TextOp::Edit, 1)],
        ),
        (
            "an old window saves a line that Holon deletes into a slot",
            vec![],
        ),
    ] {
        cases.push((
            name,
            Start::Both,
            deleted_line(window),
            Want::Has("Life about the line", |n| {
                n.what == What::Overruled(Overruled::Life)
                    && n.about == About::Line(EntityUri::block("l2"))
            }),
        ));
    }
    for (name, op, at) in [
        (
            "a person types over a line, then a start on the store from before a new line",
            HolonOp::AddAfter,
            2,
        ),
        (
            "a person types over a line, then a start on the store from before a deletion",
            HolonOp::Delete,
            2,
        ),
    ] {
        cases.push((
            name,
            Start::Both,
            older_with(op, at),
            Want::Lacks("KeptCopy", is_copy),
        ));
    }
    cases
}

fn pasted_lines_and_open_writes() -> Vec<Example> {
    let paste = |buffer, at, other| Action::Type {
        buffer,
        op: TextOp::Paste,
        at,
        other,
    };
    let ends = |kind, fault| Action::ReleaseKind { kind, fault };
    let half = |buffer| Action::Save {
        buffer,
        how: SaveHow::DeleteCreate,
    };
    let finish = || Action::Finish { buffer: 0 };
    let failed = |at, other, then: Vec<Action>| {
        let first = vec![
            open(0),
            paste(0, at, other),
            save(0),
            ends(Kind::Apply, Fault::Before),
        ];
        after(first, then)
    };
    let write_open = |then: Vec<Action>| {
        let first = vec![
            open(0),
            open(1),
            typed(0, TextOp::Edit, 0),
            typed(1, TextOp::Add, 0),
            half(0),
            save(1),
            Action::RunUntil(Kind::Change),
        ];
        after(first, then)
    };
    let whole_save = |op, at| {
        vec![
            open(0),
            open(1),
            typed(0, op, at),
            typed(1, TextOp::Add, 0),
            save(1),
            Action::RunUntil(Kind::Change),
            save(0),
            Action::Rest,
        ]
    };
    let empty = |buffer| Action::Save {
        buffer,
        how: SaveHow::EmptyThenWrite,
    };
    let value = |then: Vec<Action>| {
        let first = vec![
            holon(HolonOp::Edit, 0),
            holon(HolonOp::AddAfter, 0),
            open(1),
            Action::Settle,
            holon(HolonOp::SetTask, 2),
        ];
        after(first, then)
    };
    // The page comes off with the second half of program 1.
    let half_in_slot = |mut first: Vec<Action>| {
        first.extend([
            holon(HolonOp::Edit, 0),
            Action::RunUntil(Kind::Change),
            empty(1),
            Action::Extra(Extra::Pass { ms: 0 }),
            Action::Rest,
        ]);
        first
    };
    let copy = |n: &Notice| matches!(n.what, What::KeptCopy { .. });
    vec![
        (
            "a program saves a line without the value that it never read into a slot that lacks the line",
            Start::Upgraded,
            value(vec![open(2), empty(1), Action::Rest, late(2), Action::Rest]),
            Want::Lacks("KeptCopy", copy),
        ),
        (
            "a program types a value over one that it never read, into a slot that lacks the line",
            Start::Upgraded,
            value(vec![
                open(2),
                empty(1),
                Action::Rest,
                // In org another keyword than the one of Holon.
                Action::Type {
                    buffer: 2,
                    op: TextOp::SetTask,
                    at: 2,
                    other: 1,
                },
                late(2),
                Action::Rest,
            ]),
            Want::Stays("KeptCopy", copy),
        ),
        (
            "a program types a property beside a keyword that it never read, into a slot that lacks the line",
            Start::Upgraded,
            value(vec![
                Action::Extra(Extra::OnlyOrg),
                open(2),
                empty(1),
                Action::Rest,
                typed(2, TextOp::SetShown, 2),
                late(2),
                Action::Rest,
            ]),
            Want::Lacks("KeptCopy", copy),
        ),
        (
            "a program takes out a value that it read, into a slot that lacks the line",
            Start::Upgraded,
            value(vec![
                Action::Settle,
                open(2),
                holon(HolonOp::Edit, 2),
                empty(1),
                Action::Rest,
                Action::Extra(Extra::Text {
                    buffer: 2,
                    lines: "- w4 <<l1>>\n  - w2 <<l2>>\n- w5 <<u5>>\n",
                }),
                late(2),
                Action::Rest,
            ]),
            Want::Nothing,
        ),
        (
            "a program saves its text again into the slot of a page with an id two times",
            Start::Both,
            after(
                first_slot_saved_last(0, 0),
                vec![
                    paste(1, 0, 0),
                    holon(HolonOp::Edit, 0),
                    Action::CutSlots,
                    save(1),
                    Action::Undo { buffer: 1 },
                    Action::Rest,
                    late(1),
                    Action::Rest,
                ],
            ),
            Want::Stays("KeptCopy", copy),
        ),
        (
            "a second half lands in a slot after the save of another program",
            Start::Both,
            half_in_slot(first_slot_saved_last(2, 0)),
            Want::Stays("KeptCopy", copy),
        ),
        both(
            "a second half lands in a slot over a word of another program that the page showed",
            half_in_slot(after(first_slot_saved_last(2, 0), vec![Action::Rest])),
        ),
        both(
            "a second half lands in a slot over a word that the page showed, without a rest before",
            half_in_slot(after(
                first_slot_saved_last(2, 0),
                vec![Action::Extra(Extra::Pass { ms: 5_000 })],
            )),
        ),
        both(
            "a second half lands in a slot over a word that the page showed, then that word is saved again",
            after(
                first_slot_saved_last(2, 0),
                vec![
                    Action::Extra(Extra::Pass { ms: 5_000 }),
                    holon(HolonOp::Edit, 0),
                    Action::RunUntil(Kind::Change),
                    empty(1),
                    Action::Extra(Extra::Pass { ms: 0 }),
                    late(0),
                    Action::Rest,
                ],
            ),
        ),
        both(
            "a second half with a line that its program never typed in lands in a slot",
            half_in_slot(after(
                two_slots(),
                vec![Action::Rest, typed(0, TextOp::Edit, 2), late(0)],
            )),
        ),
        both(
            "a late save has the pasted copy of a line, without the line",
            vec![
                open(0),
                paste(0, 1, 0),
                save(0),
                typed(0, TextOp::Delete, 1),
                Action::Settle,
                late(0),
                Action::Rest,
            ],
        ),
        both(
            "the first Apply of a text with a pasted line fails",
            failed(0, 2, vec![Action::Rest]),
        ),
        both(
            "the first Apply of a text with a line pasted above its original fails",
            failed(2, 0, vec![Action::Rest]),
        ),
        both(
            "Holon edits a pasted line whose first Apply failed",
            failed(
                0,
                2,
                vec![Action::Settle, holon(HolonOp::Edit, 3), Action::Rest],
            ),
        ),
        both(
            "Holon deletes a pasted line whose first Apply failed",
            failed(
                0,
                2,
                vec![Action::Settle, holon(HolonOp::Delete, 3), Action::Rest],
            ),
        ),
        both(
            "a second half lands under an open write, and its file goes into the slot",
            write_open(vec![Action::Rest]),
        ),
        both(
            "a second half lands under an open write that fails, and deletes the line",
            write_open(vec![
                finish(),
                ends(Kind::Change, Fault::Before),
                Action::Rest,
            ]),
        ),
        both(
            "a second half lands under an open write whose end is not known",
            write_open(vec![
                finish(),
                ends(Kind::Change, Fault::After),
                Action::Rest,
            ]),
        ),
        both(
            "a write breaks off when the page is off its path, and an old text goes there",
            page_off(broke(), vec![save(0)]),
        ),
        both(
            "the process ends when the page is off its path, and an old text goes there",
            page_off(CRASH, vec![save(0)]),
        ),
        both(
            "an old text goes where a write broke off, then a person types over the word of Holon",
            page_off(broke(), vec![save(0), typed(2, TextOp::Edit, 0), save(2)]),
        ),
        both(
            "a second half lands where the first step of a write left the path free",
            write_open(vec![
                ends(Kind::Change, Fault::None),
                finish(),
                Action::Rest,
            ]),
        ),
        both(
            "the user deletes the page under an open write, and a second half lands there",
            write_open(vec![Action::DeleteFile, finish(), Action::Rest]),
        ),
        both(
            "a second half lands under an open write, then a stop",
            write_open(vec![
                finish(),
                ends(Kind::Change, Fault::None),
                Action::Stop,
                Action::Rest,
            ]),
        ),
        both(
            "a whole save lands under an open write, and its file goes into the slot",
            whole_save(TextOp::Edit, 0),
        ),
        both(
            "a whole save without a line of the page lands under an open write",
            whole_save(TextOp::Delete, 1),
        ),
        both(
            "a program that read a line takes it out, and lands where a write left the path free",
            vec![
                open(1),
                paste(1, 0, 0),
                save(1),
                Action::Settle,
                open(0),
                typed(0, TextOp::Delete, 2),
                half(0),
                save(1),
                Action::RunUntil(Kind::Change),
                ends(Kind::Change, Fault::None),
                finish(),
                Action::Rest,
            ],
        ),
    ]
}

/// The save of the page is cut in a letter while the text of a slot waits. The
/// core takes the slot in, and the page stays refused.
fn slot_beside_a_cut_page() -> Vec<Example> {
    let cut = |steps| {
        let end = vec![
            Action::CutSlots,
            save(0),
            Action::Settle,
            Action::Advance { ms: 20_000 },
            Action::Settle,
            Action::Extra(Extra::CutAsked),
            Action::Rest,
        ];
        after(steps, end)
    };
    let word = |buffer, at| vec![typed(buffer, TextOp::Edit, at), late(buffer)];
    let two = || after(two_slots(), vec![Action::Rest]);
    vec![
        both(
            "the page is cut in a letter, and the slot of its program waits with the same word",
            cut(after(slot_open(), word(0, 1))),
        ),
        both(
            "the page is cut in a letter, and the slot of another program waits with a word",
            cut(after(two(), word(1, 1))),
        ),
        both(
            "the page is cut in a letter, and the slots of two programs wait with a word for one line",
            cut(after(two(), after(word(1, 1), word(0, 1)))),
        ),
        both(
            "the page is cut in a letter, and the slot that waits lacks a line",
            cut(after(
                slot_open(),
                vec![typed(0, TextOp::Delete, 1), late(0)],
            )),
        ),
        both(
            "the page is cut in a letter, and the slot that waits has a new line",
            cut(after(slot_open(), vec![typed(0, TextOp::Add, 1), late(0)])),
        ),
    ]
}

/// Two programs save one line into two slots, and the later one saves its word
/// (w8) over the page too. A save of the records that hangs in the job for its
/// slot brings the next try behind the end of the earlier slot (w7).
fn page_saved_after_two_slots() -> Vec<Example> {
    let [fails, listed] = [Fault::Before, Fault::None].map(|fault| Action::ReleaseKind {
        kind: Kind::List,
        fault,
    });
    let hangs = Action::Release {
        at: 0,
        fault: Fault::Hang,
    };
    let case = |name, faults: Vec<Action>, stands| {
        let mut steps = after(vec![Action::AtOnce], first_slot_saved_last(1, 620_000));
        steps.push(save(0));
        steps.extend(faults);
        steps.extend([Action::Rest, newest(stands)]);
        both(name, steps)
    };
    vec![
        case(
            "the job for the later of two slots hangs until the earlier one ended, and its program saved the page too",
            vec![fails.clone(), hangs.clone()],
            "w8",
        ),
        case("the same, and no call hangs", vec![fails], "w8"),
        case(
            "the same, and the listing ends well",
            vec![listed, hangs],
            "w8",
        ),
    ]
}

/// A program saves two words late, takes the second one back and saves again.
fn last_save_has_the_synced_word() -> Vec<Example> {
    let edit = |buffer| vec![typed(buffer, TextOp::Edit, 2), late(buffer)];
    let undo = || Action::Undo { buffer: 0 };
    let pass = || Action::Extra(Extra::Pass { ms: 2_000 });
    let two = |last: Vec<Action>| {
        let first = after(two_slots(), after(vec![Action::Rest], edit(0)));
        let other = after(vec![pass()], edit(1));
        after(first, after(after(other, edit(0)), last))
    };
    let one = |last: Vec<Action>| {
        let first = after(slot_open(), edit(0));
        after(first, after(after(vec![pass()], edit(0)), last))
    };
    let rename = Action::Save {
        buffer: 0,
        how: SaveHow::Rename,
    };
    vec![
        both(
            "a program saves the synced word over the page beside two slots, then Holon has a bad text",
            two(vec![undo(), save(0), holon(HolonOp::EditBad, 0)]),
        ),
        both(
            "a program saves the synced word over the page beside two slots",
            two(vec![undo(), save(0), Action::Rest, newest("w8")]),
        ),
        both(
            "a program saves the synced word over the page, then Holon has a bad text",
            one(vec![undo(), save(0), holon(HolonOp::EditBad, 0)]),
        ),
        both(
            "a program saves the synced word over the page",
            one(vec![undo(), save(0), Action::Rest, newest("w6")]),
        ),
        both(
            "a program saves the synced word late, and the word of the other slot stands",
            two(vec![undo(), late(0), Action::Rest, newest("w7")]),
        ),
        both(
            "a program exchanges the page for one with the synced word",
            one(vec![undo(), rename, Action::Rest, newest("w6")]),
        ),
    ]
}

/// A take-in whose Apply the store refuses for ever owes no rows; the next one
/// that lands does.
fn rows_of_a_refused_take_in() -> Vec<Example> {
    use Action::*;
    let ends = |kind, fault| ReleaseKind { kind, fault };
    let refused = |then| {
        after(
            vec![
                holon(HolonOp::SetPart, 0),
                holon(HolonOp::Edit, 0),
                Rest,
                Crash { back: 1 },
                ends(Kind::Apply, Fault::Never),
            ],
            then,
        )
    };
    let pass = Action::Extra(self::Extra::Pass { ms: 700_000 });
    let edited = |mut then: Vec<Action>| {
        then.splice(0..0, [typed(0, TextOp::Edit, 1), save(0)]);
        then
    };
    let follow_fails = |then| {
        after(
            vec![holon(HolonOp::SetPart, 0), Rest, open(0)],
            after(edited(vec![ends(Kind::Follow, Fault::Before)]), then),
        )
    };
    vec![
        both(
            "the store refuses the text of the file after a start with an older store",
            refused(vec![WatchLost, Advance { ms: 600_100 }, Rest, Rest]),
        ),
        both(
            "the person puts a refused text with a shown value aside",
            refused(vec![
                pass.clone(),
                Action::Answer {
                    at: 0,
                    pick: 0,
                    agent: false,
                    old: false,
                },
                Rest,
                Rest,
            ]),
        ),
        both(
            "a program edits a refused text with a shown value",
            refused(after(vec![pass, open(0)], edited(vec![Rest, Rest]))),
        ),
        both(
            "the follow of a shown value fails",
            follow_fails(vec![Rest, Rest]),
        ),
        both(
            "the follow of a shown value fails, and the store refuses the next text",
            follow_fails(edited(vec![ends(Kind::Apply, Fault::Never), Rest, Rest])),
        ),
    ]
}

/// A text of a slot is in the store, and the write of the page with it is
/// refused. Holon deletes the line of this text, and the program saves its old
/// text over the page.
fn deleted_beside_an_open_write() -> Vec<Example> {
    let damage = || Action::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let refused = || Action::ReleaseKind {
        kind: Kind::Change,
        fault: Fault::Before,
    };
    let delete = || holon(HolonOp::Delete, 2);
    // The only slot with a new text has w6 in the third line.
    let one = |then| {
        let first = vec![
            Action::Rest,
            damage(),
            typed(0, TextOp::Edit, 2),
            late(0),
            Action::Extra(Extra::Pass { ms: 2_000 }),
            damage(),
        ];
        after(after(two_slots(), first), then)
    };
    let two = |then| after(first_slot_saved_last(2, 0), then);
    let again = |crash| vec![refused(), crash, delete(), save(0), Action::Rest];
    let older = || Action::Crash { back: 1 };
    let asked = |word| Action::Extra(Extra::Excused(word, None));
    let gone = |word| Action::Extra(Extra::Excused(word, Some(Why::Removed)));
    let copied = |name, steps| {
        let kept = Want::Has("KeptCopy", |n| matches!(n.what, What::KeptCopy { .. }));
        (name, Start::Both, steps, kept)
    };
    vec![
        both(
            "the write that a start finds open has a word, its line is deleted, and the program saves it again",
            one(after(again(CRASH), vec![gone("w6")])),
        ),
        both(
            "the same, and an earlier save in another slot brings the line back",
            two(after(again(CRASH), vec![gone("w8")])),
        ),
        both(
            "the deletion is saved, then a stop, and the program saves the deleted line again",
            one(vec![
                refused(),
                delete(),
                release(Kind::Save),
                Action::Extra(Extra::StoreSaved),
                CRASH,
                save(0),
                Action::Rest,
                gone("w6"),
            ]),
        ),
        both(
            "without a start the save brings the deleted line back",
            one(vec![
                refused(),
                delete(),
                save(0),
                Action::Rest,
                newest("w6"),
                asked("w6"),
            ]),
        ),
        both(
            "the open write has landed after the start, and the save brings the deleted line back",
            one(vec![
                refused(),
                CRASH,
                Action::Rest,
                delete(),
                Action::Rest,
                save(0),
                Action::Rest,
                newest("w6"),
                asked("w6"),
            ]),
        ),
        both(
            "a stop takes the deletion away, and the line of the open write stands",
            one(vec![
                refused(),
                delete(),
                CRASH,
                save(0),
                Action::Rest,
                newest("w6"),
                asked("w6"),
            ]),
        ),
        both(
            "a new word in the deleted line of an open write stands",
            one(vec![
                refused(),
                CRASH,
                delete(),
                typed(0, TextOp::Edit, 2),
                save(0),
                Action::Rest,
                newest("w8"),
            ]),
        ),
        copied(
            "an older store never showed the word of the open write, and it stands and is kept",
            one(after(again(older()), vec![newest("w6"), asked("w6")])),
        ),
        copied(
            "an older store beside two slots never showed the word of the open write",
            two(after(again(older()), vec![newest("w8"), asked("w8")])),
        ),
    ]
}

/// Two programs save one line late into slots, the first one without the id
/// of the line, while the page of Holon is damaged. The second one then saves
/// the page. The word of the slot that was first saved earlier can stand, the
/// word of the page is then in a kept copy.
fn an_earlier_slot_without_the_id_and_a_repaired_page() -> Vec<Example> {
    use Action as A;
    let open = |buffer| A::Open { buffer };
    let edit = || A::Holon {
        op: HolonOp::Edit,
        at: 0,
        other: 0,
    };
    let ty = |buffer| A::Type {
        buffer,
        op: TextOp::Edit,
        at: 2,
        other: 0,
    };
    let late = |buffer| A::Late { buffer };
    let damage = || A::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let pass = |ms| A::Extra(Extra::Pass { ms });
    let slots = |head: Vec<A>, first_bare: bool, damaged: bool, rest: bool| {
        let mut steps = vec![A::AtOnce];
        steps.extend(head);
        steps.push(A::Rest);
        steps.extend(damaged.then(damage));
        if first_bare {
            steps.extend([ty(0), late(0)]);
        }
        steps.extend([pass(2000), ty(1), late(1), pass(310_000), ty(0), late(0)]);
        // Only a damaged page makes the slots wait.
        if damaged {
            steps.extend([A::Extra(Extra::SlotsWait { older: 0, newer: 1 }), damage()]);
        }
        steps.extend(rest.then_some(A::Rest));
        steps.extend([
            ty(1),
            A::Save {
                buffer: 1,
                how: SaveHow::InPlace,
            },
        ]);
        steps
    };
    let bare = || vec![open(0), edit(), A::Settle, open(1), edit(), A::Settle];
    let case = |name, steps| (name, Start::Both, steps, Want::Nothing);
    vec![
        case(
            "an earlier slot without the id stands over a later save of the repaired page",
            slots(bare(), true, true, false),
        ),
        case(
            "an earlier slot without the id and a later save of a page that was not damaged",
            slots(bare(), true, false, false),
        ),
        case(
            "a slot without the id first saved after the other slot, and the repaired page",
            slots(bare(), false, true, false),
        ),
        case(
            "an earlier slot without the id, a rest, and a save of the repaired page",
            slots(bare(), true, true, true),
        ),
    ]
}

/// An Apply ends with an unknown end; a program pastes a copy of a line with
/// its id and a new word before the next take-in.
pub fn pasted_above_unknown() -> Vec<Example> {
    let until = || Action::RunUntil(Kind::Apply);
    let ends = |kind, fault| Action::ReleaseKind { kind, fault };
    let good = || ends(Kind::Apply, Fault::None);
    let paste = |other| Action::Type {
        buffer: 0,
        op: TextOp::Paste,
        at: 3,
        other,
    };
    let deliver = || Action::Deliver {
        at: 0,
        double: false,
    };
    let release = |fault| Action::Release { at: 3, fault };
    let form = |edits: bool, below: bool, fault| {
        let mut s = vec![
            holon(HolonOp::AddAfter, 1),
            holon(HolonOp::AddAfter, 2),
            Action::Rest,
            open(0),
        ];
        s.extend((0..4).map(|at| typed(0, TextOp::Edit, at)));
        s.push(save(0));
        if edits {
            for at in 0..3 {
                s.extend([until(), holon(HolonOp::Edit, at), good()]);
            }
            s.push(ends(Kind::ApplyDecided, Fault::Never));
        }
        s.extend([until(), paste(if below { 3 } else { 6 }), save(0)]);
        if edits {
            s.extend([
                deliver(),
                release(Fault::None),
                holon(HolonOp::SetTask, 0),
                deliver(),
                release(fault),
            ]);
        } else {
            s.push(ends(Kind::Apply, fault));
        }
        s
    };
    vec![
        both(
            "Holon edits, the Apply ends After",
            form(true, false, Fault::After),
        ),
        both("the Apply ends After", form(false, false, Fault::After)),
        both("the Apply ends good", form(false, false, Fault::None)),
        both(
            "the Apply ends After, the paste below",
            form(false, true, Fault::After),
        ),
        both(
            "the Apply ends After, a crash before the next take-in",
            after(form(false, false, Fault::After), vec![CRASH]),
        ),
    ]
}

/// Two programs save one line late into slots while the page of Holon is
/// damaged; one of them saves a garbled page between. The later slot word is in
/// a kept copy with its notice.
fn a_garbled_save_between_two_late_halves() -> Vec<Example> {
    use Action as A;
    let open = |buffer| A::Open { buffer };
    let edit = || A::Holon {
        op: HolonOp::Edit,
        at: 0,
        other: 0,
    };
    let ty = |buffer, op| A::Type {
        buffer,
        op,
        at: 2,
        other: 0,
    };
    let late = |buffer| A::Late { buffer };
    let damage = || A::DamagePage {
        at: 1,
        lines_gone: false,
    };
    let pass = |ms| A::Extra(Extra::Pass { ms });
    let steps = vec![
        A::AtOnce,
        open(0),
        edit(),
        A::Settle,
        open(1),
        edit(),
        A::Settle,
        A::Rest,
        damage(),
        ty(0, TextOp::Edit),
        late(0),
        pass(2000),
        ty(1, TextOp::Edit),
        late(1),
        pass(0),
        ty(0, TextOp::Edit),
        late(0),
        A::Extra(Extra::SlotsWait { older: 0, newer: 1 }),
        damage(),
        A::Type {
            buffer: 0,
            op: TextOp::Garble,
            at: 0,
            other: 0,
        },
        A::Save {
            buffer: 1,
            how: SaveHow::DeleteCreate,
        },
        A::Save {
            buffer: 0,
            how: SaveHow::InPlace,
        },
        open(0),
    ];
    vec![(
        "a garbled save between two late halves keeps the later slot word in a copy",
        Start::Both,
        steps,
        Want::Nothing,
    )]
}

fn both_sides_lack_a_page_of_the_older_app() -> Vec<Example> {
    use Action as A;
    vec![(
        "Holon deletes a page of the older app before it read the file, and a program deletes the file",
        Start::Upgraded,
        vec![A::AtOnce, A::DeletePage, A::DeleteFile, A::Rest],
        Want::Nothing,
    )]
}

fn a_record_that_landed_with_a_failure() -> Vec<Example> {
    use Action as A;
    let first = |then: Vec<Action>| {
        let fails = A::ReleaseKind {
            kind: Kind::SaveRecords,
            fault: Fault::After,
        };
        [vec![A::AtOnce, fails, A::DeletePage], then].concat()
    };
    vec![
        (
            "the record of a first write lands with a failure, and Holon deletes the page",
            Start::PageOnly,
            first(vec![A::Rest]),
            Want::Nothing,
        ),
        (
            "the record of a first write lands with a failure, Holon deletes the page and stops",
            Start::PageOnly,
            first(vec![A::Rest, A::Stop, A::Rest]),
            Want::Nothing,
        ),
        (
            "the record of a first write lands with a failure, Holon deletes the page and crashes at once",
            Start::PageOnly,
            first(vec![A::Crash { back: 0 }, A::Rest]),
            Want::Nothing,
        ),
        (
            "the record of a first write lands with a failure, and the page stays",
            Start::PageOnly,
            vec![
                A::AtOnce,
                A::ReleaseKind {
                    kind: Kind::SaveRecords,
                    fault: Fault::After,
                },
                A::Rest,
            ],
            Want::Nothing,
        ),
    ]
}

fn the_note_of_a_page_that_lives_stands() -> Vec<Example> {
    use Action as A;
    let life = |n: &Notice| {
        n.what == What::Overruled(Overruled::Life) && n.about == About::Line(page_id())
    };
    let back_then = |then: Vec<Action>| {
        let back = vec![open(0), typed(0, TextOp::Edit, 0), save(0), A::DeletePage];
        [back, vec![A::Rest], then, vec![A::Rest]].concat()
    };
    vec![
        (
            "a page that Holon deleted lives, and the second half of a save adds lines",
            Start::FileOnly,
            vec![
                open(0),
                typed(0, TextOp::AddBlock(3), 4),
                open(2),
                A::Type {
                    buffer: 2,
                    op: TextOp::Unwrap,
                    at: 1,
                    other: 7,
                },
                A::Save {
                    buffer: 0,
                    how: SaveHow::EmptyThenWrite,
                },
                late(2),
                A::DeletePage,
                A::Rest,
            ],
            Want::Stays("that the page lives on", life),
        ),
        (
            "a page that Holon deleted lives, and a later save adds a line",
            Start::Both,
            back_then(vec![open(1), typed(1, TextOp::AddBlock(1), 1), save(1)]),
            Want::Stays("that the page lives on", life),
        ),
        (
            "a page that Holon deleted lives, and Holon deletes it again",
            Start::Both,
            back_then(vec![A::DeletePage]),
            Want::Ends("that the page lives on", life),
        ),
    ]
}

fn a_cut_after_a_take_in_that_did_not_land() -> Vec<Example> {
    use Action as A;
    let cut_after = |fault| {
        vec![
            open(0),
            typed(0, TextOp::Edit, 0),
            save(0),
            A::ReleaseKind {
                kind: Kind::Apply,
                fault,
            },
            open(1),
            typed(1, TextOp::CutBlock(1), 3),
            save(1),
            A::Rest,
        ]
    };
    let stays = |n: &Notice| super::notices::lines_stay(n).is_some();
    vec![
        (
            "a take-in does not land, and a program cuts its line",
            Start::Both,
            cut_after(Fault::Before),
            Want::Lacks("that the lines stay", stays),
        ),
        (
            "a take-in lands without an answer, and a program cuts its line",
            Start::Both,
            cut_after(Fault::After),
            Want::Only("that the lines stay", stays),
        ),
    ]
}

fn a_cut_file_at_the_path_of_a_page_that_is_back() -> Vec<Example> {
    use Action as A;
    // A rest lets the program save its whole text.
    let settled = || vec![A::Settle, A::Advance { ms: 20_000 }, A::Settle];
    let gone = |then: Vec<Action>| {
        let gone = vec![open(2), A::DeletePage, A::DeleteFile, A::Rest];
        let cut = vec![A::CutSlots, save(2), save(2)];
        let asked = vec![A::Extra(Extra::CutAsked), A::Rest];
        [gone, cut, then, vec![A::PageBack], settled(), asked].concat()
    };
    vec![
        (
            "a page is back, and the text at its path ends in the middle of a letter",
            Start::Both,
            gone(vec![]),
            Want::Nothing,
        ),
        (
            "a text that ends in the middle of a letter stands, and then its page is back",
            Start::Both,
            gone(settled()),
            Want::Nothing,
        ),
    ]
}

fn a_cut_of_a_line_that_only_the_first_try_made() -> Vec<Example> {
    use Action as A;
    let cut_after = |fault, between: Vec<Action>| {
        let first = vec![
            open(0),
            typed(0, TextOp::AddBlock(1), 0),
            save(0),
            A::ReleaseKind {
                kind: Kind::Apply,
                fault,
            },
        ];
        let cut = vec![open(1), typed(1, TextOp::CutBlock(1), 0), save(1), A::Rest];
        [first, between, cut].concat()
    };
    let stays = |n: &Notice| super::notices::lines_stay(n).is_some();
    let told = Want::Only("that the lines stay", stays);
    vec![
        (
            "a new line does not land, and a program cuts it",
            Start::Both,
            cut_after(Fault::Before, vec![]),
            Want::Lacks("that the lines stay", stays),
        ),
        (
            "a new line lands without an answer, and a program cuts it",
            Start::Both,
            cut_after(Fault::After, vec![]),
            told,
        ),
        (
            "a new line of a new file lands without an answer, and a program cuts it",
            Start::FileOnly,
            cut_after(Fault::After, vec![]),
            told,
        ),
        (
            "a new line lands without an answer, Holon crashes, and a program cuts it",
            Start::Both,
            cut_after(Fault::After, vec![A::Crash { back: 0 }]),
            Want::Lacks("that the lines stay", stays),
        ),
        (
            "a new line lands without an answer, the store is saved, Holon crashes, and a program cuts it",
            Start::Both,
            cut_after(
                Fault::After,
                vec![
                    A::ReleaseKind {
                        kind: Kind::Save,
                        fault: Fault::None,
                    },
                    A::Crash { back: 0 },
                ],
            ),
            told,
        ),
    ]
}

fn a_mark_of_a_new_file_that_landed_with_a_failure() -> Vec<Example> {
    use Action as A;
    let fails = |kind, fault| A::ReleaseKind { kind, fault };
    let marked = |then: Vec<Action>| {
        let first = vec![A::AtOnce, fails(Kind::SaveRecords, Fault::After)];
        [first, then, vec![A::Rest, A::Stop, A::Rest]].concat()
    };
    vec![
        (
            "the mark of a new file lands with a failure, and the file stays",
            Start::FileOnly,
            marked(vec![]),
            Want::Nothing,
        ),
        (
            "the mark of a new file lands with a failure, and Holon deletes the page",
            Start::FileOnly,
            marked(vec![A::Rest, A::DeletePage]),
            Want::Nothing,
        ),
        (
            "the mark of a new file lands with a failure, its store change has no answer, and page and file go",
            Start::FileOnly,
            marked(vec![
                fails(Kind::Apply, Fault::After),
                A::DeletePage,
                A::DeleteFile,
            ]),
            Want::Nothing,
        ),
        (
            "the mark of a new file lands with a failure, its store change has no answer, and Holon crashes",
            Start::FileOnly,
            marked(vec![fails(Kind::Apply, Fault::After), A::Crash { back: 0 }]),
            Want::Nothing,
        ),
        (
            "the mark of a new file lands with a failure, page and file go, and Holon crashes",
            Start::FileOnly,
            marked(vec![
                fails(Kind::Apply, Fault::After),
                A::DeletePage,
                A::DeleteFile,
                A::Crash { back: 0 },
            ]),
            Want::Nothing,
        ),
    ]
}
