//! The ends of the process in a case, and the repair of a bad line.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::Block;
use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_file_sync::decide::Job;
use holon_file_sync::file_port::DiskSeen;
use holon_file_sync::file_port::FileChange;
use holon_file_sync::file_port::FileEnd;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::LineNote;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::TakenText;
use holon_file_sync::store_port::Applied;
use holon_file_sync::store_port::BlockWrite;
use holon_file_sync::store_port::Place;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;

use super::calls::Call;
use super::calls::Kind;
use super::case::Case;
use super::case::Expect;
use super::case::FILE;
use super::case::NO_BASE;
use super::case::OLDER_STORE;
use super::case::page_id;
use super::disk::Fault;
use super::driver::MarkedNew;
use super::driver::World;
use super::editors::page_lines;
use super::format::SHOWN;
use super::format::read_outline;
use super::oracle::Side;
use super::oracle::block_words;
use super::oracle::copied_words;
use super::oracle::hidden_values;
use super::oracle::store_full;
use super::oracle::store_lines;
use super::oracle::store_words;
use super::oracle::text_lines;
use super::oracle::words_in;
use super::page_deleted::lacks_known;
use super::places::Layout;
use super::sides::Rows;
use super::store::StoreState;

pub const BACK_NOT_SAVED: &str = "a word that Holon brought back is in no saved store";

const STOP_BESIDE_UNREAD: &str = "a stop beside a page text that nobody took in";

/// Known limit.
pub const WRITE_NOT_READ: &str =
    "a write that nobody could read before the stop, the edit waits for the next start";

/// The text of the last write of the page in this process, when a program had
/// the page open at its end, and no other work on the page began since.
#[derive(Default)]
pub struct WriteNotRead(Option<String>);

impl WriteNotRead {
    pub fn job(&mut self, job: &Job) {
        if !matches!(job, Job::TakeSlot(_)) {
            self.0 = None;
        }
    }

    pub fn ended(&mut self, change: &FileChange, end: &FileEnd) {
        self.0 = match (change, end) {
            (
                FileChange::New { text, .. } | FileChange::Exchange { text, .. },
                FileEnd::Changed { now: None, .. },
            ) => Some(text.to_string()),
            _ => None,
        };
    }

    /// Only a take-in ends such a write, and none starts after a stop: an edit
    /// that the saved store has waits for the next start.
    fn holds_back(&self, file: &str, page_saved: bool) -> bool {
        page_saved && self.0.as_deref() == Some(file)
    }
}

#[test]
fn an_edit_waits_for_the_next_start_only_behind_a_write_that_nobody_read() {
    let file = FileKey::parse(FILE).unwrap();
    let new = FileChange::New {
        path: file.clone(),
        text: "a".into(),
    };
    let ended = |now| FileEnd::Changed {
        came_off: None,
        now,
    };
    let not_read = || {
        let mut write = WriteNotRead::default();
        write.ended(&new, &ended(None));
        write
    };
    assert!(not_read().holds_back("a", true));
    assert!(
        !not_read().holds_back("a", false),
        "the saved store lacks the edit"
    );
    assert!(
        !not_read().holds_back("b", true),
        "another text in the file"
    );
    assert!(!WriteNotRead::default().holds_back("a", true), "no write");
    for end in [
        ended(Some(DiskSeen::FolderNotPresent)),
        FileEnd::NotNew,
        FileEnd::NotKnown(Reason("the write broke off".into())),
    ] {
        let mut write = not_read();
        write.ended(&new, &end);
        assert!(!write.holds_back("a", true), "{end:?}");
    }
    for (job, waits) in [
        (Job::TakeIn(file.clone()), false),
        (Job::WriteOut(page_id()), false),
        (Job::TakeSlot(SlotName("s1".into())), true),
    ] {
        let mut write = not_read();
        write.job(&job);
        assert_eq!(write.holds_back("a", true), waits, "{job:?}");
    }
}

/// The lines of `permitted` with a saved note PutBack.
fn noted(notes: &[LineNote], mut permitted: BTreeSet<EntityUri>) -> BTreeSet<EntityUri> {
    permitted.retain(|id| {
        let saved = |n: &LineNote| matches!(n, LineNote::PutBack { line, .. } if line == id);
        notes.iter().any(saved)
    });
    permitted
}

#[test]
fn only_a_permitted_and_saved_note_stays_permitted_over_a_crash() {
    let [a, b] = ["a", "b"].map(EntityUri::block);
    let put_back = LineNote::PutBack {
        line: a.clone(),
        seen: TextHash::of("a"),
    };
    let overruled = LineNote::Overruled {
        line: a.clone(),
        what: Overruled::Life,
    };
    let only = |id: &EntityUri| BTreeSet::from([id.clone()]);
    assert_eq!(noted(std::slice::from_ref(&put_back), only(&a)), only(&a));
    for (notes, permitted) in [
        (vec![], only(&a)),
        (vec![overruled], only(&a)),
        (vec![put_back.clone()], only(&b)),
        (vec![put_back], BTreeSet::new()),
    ] {
        assert_eq!(noted(&notes, permitted), BTreeSet::new());
    }
}

/// The line has this shown value, or had it when it was deleted.
fn has_shown(store: &StoreState, id: &EntityUri, value: &Value) -> bool {
    let deleted = || store.deleted.get(id).map(|l| &l.block);
    let block = store.blocks.get(id).or_else(deleted);
    block.and_then(|b| b.properties.get(SHOWN)) == Some(value)
}

#[test]
fn a_store_has_the_value_of_a_line_that_it_deleted() {
    let id = EntityUri::block("l2");
    let mut block = Block::new_text(id.clone(), page_id(), "w2");
    let value = Value::String("w4~more".into());
    block.properties.insert(SHOWN.into(), value.clone());
    let mut live = StoreState::default();
    live.blocks.insert(id.clone(), block.clone());
    let mut gone = StoreState::default();
    let place = Place {
        parent: page_id(),
        after: None,
    };
    gone.deleted
        .insert(id.clone(), StoredBlock { block, place });
    assert!(has_shown(&live, &id, &value) && has_shown(&gone, &id, &value));
    assert!(!has_shown(&live, &id, &Value::String("w5~more".into())));
    assert!(!has_shown(&StoreState::default(), &id, &value));
}

/// Known limit.
pub const BACK_BESIDE_NEW_LINE: &str =
    "a line without an id in the last sync, deleted in Holon, is back with an older store";

/// The words of the lines that Holon deleted and that the store of the start
/// has again, where the last sync of the page had such a line without an id:
/// the record names it as a new line already, so both stand. `deleted_bare`:
/// the page had no id for them when Holon deleted them. After the write
/// with the new id only this tells it.
fn back_beside_new_line(
    gone: &BTreeMap<EntityUri, StoredBlock>,
    start: &StoreState,
    base: &str,
    new_ids: &[EntityUri],
    deleted_bare: &BTreeSet<EntityUri>,
) -> BTreeSet<String> {
    let lines = read_outline(base).map(|o| o.lines).unwrap_or_default();
    let bare = |text: &str| lines.iter().any(|l| l.id.is_none() && l.text == text);
    let new = |id: &EntityUri| !start.is_live(id);
    let named = new_ids.iter().any(new);
    let written: BTreeSet<String> = lines
        .iter()
        .filter(|l| l.id.as_ref().is_some_and(|id| new(&EntityUri::block(id))))
        .flat_map(|l| words_in(&l.text))
        .collect();
    gone.iter()
        .filter(|(id, _)| start.is_live(id))
        .flat_map(|(id, line)| {
            let mut words = words_in(&line.block.content);
            if !(named && bare(&line.block.content)) {
                words.retain(|w| deleted_bare.contains(id) && written.contains(w));
            }
            words
        })
        .collect()
}

/// Each condition alone keeps the word at one place. The core makes no second
/// line in the other forms, so they are called directly.
#[test]
fn a_line_stands_two_times_only_when_an_older_store_brings_it_back() {
    let (l3, new) = (EntityUri::block("l3"), EntityUri::block("new"));
    let block = |id: &EntityUri| Block::new_text(id.clone(), page_id(), "w3");
    for line in ["w3", "w3 <<l3>>", "w3 <<new>>", "w4 <<new>>"] {
        for form in 0..32 {
            let [older, deleted, named, noted, has_new] =
                [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
            let base = format!("#+ID: p1\n#+TITLE: page\n- {line}\n");
            let mut start = StoreState::default();
            for id in [older.then_some(&l3), has_new.then_some(&new)] {
                start.blocks.extend(id.map(|id| (id.clone(), block(id))));
            }
            let place = Place {
                parent: page_id(),
                after: None,
            };
            let stored = StoredBlock {
                block: block(&l3),
                place,
            };
            let gone = BTreeMap::from_iter(deleted.then(|| (l3.clone(), stored)));
            let new_ids = Vec::from_iter(named.then(|| new.clone()));
            let deleted_bare = BTreeSet::from_iter(noted.then(|| l3.clone()));
            let twice = back_beside_new_line(&gone, &start, &base, &new_ids, &deleted_bare);
            let known = match line {
                "w3" => named,
                "w3 <<new>>" => noted,
                _ => false,
            };
            let excused = older && deleted && !has_new && known;
            let want = BTreeSet::from_iter(excused.then(|| "w3".to_string()));
            assert_eq!(twice, want, "{line}, form {form}");
        }
    }
}

/// The deletions in the saved store go on. On a store that went back
/// (`went_back`) they do so only when it has all that the record knows
/// (`known`): then nothing shows that a later store was there.
fn deletions_count(saved: &StoreState, went_back: bool, known: Option<&StoreVersion>) -> bool {
    !went_back || known.is_some_and(|known| saved.contains(known))
}

#[test]
fn a_store_that_went_back_deletes_only_when_the_record_knows_no_later_one() {
    let saved = StoreState {
        version: BTreeMap::from([(1, 2)]),
        ..StoreState::default()
    };
    for (known, later) in [
        (Some("1=1"), false),
        (Some("1=2"), false),
        (Some("1=3"), true),
        (Some("1=2,2=1"), true),
        (None, true),
    ] {
        let known = known.map(|known| StoreVersion(known.into()));
        assert!(deletions_count(&saved, false, known.as_ref()));
        assert_eq!(
            deletions_count(&saved, true, known.as_ref()),
            !later,
            "{known:?}"
        );
    }
}

/// The lines without an id in the last sync that this store has deleted.
pub fn deleted_without_id(store: &StoreState, base: &str) -> BTreeSet<EntityUri> {
    let lines = read_outline(base).map(|o| o.lines).unwrap_or_default();
    let bare = |text: &str| lines.iter().any(|l| l.id.is_none() && l.text == text);
    let deleted = store.deleted.iter();
    deleted
        .filter(|(_, line)| bare(&line.block.content))
        .map(|(id, _)| id.clone())
        .collect()
}

impl Case<'_> {
    /// The program is told to stop, runs until rest or its time is over, and
    /// starts again. What only Holon typed is in the file at that rest.
    pub fn stop(&mut self) {
        let quiet = self.faults == 0
            && !self.bad
            && !self.world.disk.folder_gone
            && !self.world.disk.page_unreadable
            && !self.world.back_unlisted
            && self.world.store.damage.is_none()
            && self.world.hung.is_empty()
            && self.world.parked.is_empty()
            && self.half.iter().all(Option::is_none);
        let open = self.world.hub.any_open(|c| matches!(c, Call::Change(..)));
        // Before the first listing nobody knows if the page has a file: the
        // stop makes none, and the next start does.
        let no_first_file = !self.world.listed && self.world.disk.text(FILE).is_none();
        let deleted_for =
            (self.person_deleted.as_ref()).map(|_| self.world.now.awake - self.world.file_went_at);
        let rested = self.world.stop();
        let notices = self.world.core.as_ref().unwrap().notices();
        let asked = notices.iter().any(super::notices::gone_with_news);
        self.world.counts.add(match (rested, open) {
            (true, true) => "stop with an open write",
            (true, false) => "stop comes to rest",
            (false, _) => "stop cut off by its time limit",
        });
        if quiet && !rested {
            self.world
                .violations
                .push("a stop without any fault took more than its time limit".into());
        }
        // Only the next start can tell if that write landed.
        let start_ends_write = !self.world.first_taken
            && self
                .world
                .records
                .disk
                .files
                .iter()
                .any(|r| r.open_write.is_some());
        let one_side = self.typed_holon && !self.typed_file && self.no_old_text.is_none();
        let mut expect = None;
        if quiet && rested && one_side && !no_first_file && start_ends_write {
            let mut saved = self.world.store.clone();
            saved.mem = saved.saved.clone();
            let page = store_full(&self.world.store, &page_id());
            if store_full(&saved, &page_id()) != page {
                self.world.violations.push(format!(
                    "a stop before the first take-in, beside an open write: the saved store is not the page\npage {page:?}"
                ));
            }
            self.world
                .counts
                .add("stop before the first take-in, beside an open write");
            expect = Some(Expect::Holon(page));
        } else if quiet && rested && one_side && !no_first_file {
            let (store, file) = (
                store_lines(&self.world.store, &page_id()),
                text_lines(&self.file_text()),
            );
            let mut saved = self.world.store.clone();
            saved.mem = saved.saved.clone();
            let page = store_full(&self.world.store, &page_id());
            let page_saved = store_full(&saved, &page_id()) == page;
            if file.as_ref() != Ok(&store)
                && self
                    .world
                    .write_not_read
                    .holds_back(&self.file_text(), page_saved)
            {
                self.world.counts.add(WRITE_NOT_READ);
                expect = Some(Expect::Holon(page));
            } else if file.as_ref() != Ok(&store)
                && (self.world.removal).leaves_file_at_stop(self.world.page_is_deleted())
            {
                self.world.counts.add(super::page_deleted::STOP_NEVER_READ);
            } else if self.no_base_yet == Some(NO_BASE)
                && !self.world.first_taken
                && self.world.page_is_deleted()
            {
                // Nothing tells if the file has news: the page lives on.
                self.world.counts.add(super::page_deleted::STOP_NO_BASE);
            } else if super::no_file::may_be_missing_at_stop(
                self.world.file_deleted,
                self.world.disk.text(FILE),
            ) {
                self.world
                    .counts
                    .add(super::page_deleted::STOP_WITHOUT_FILE);
                expect = Some(Expect::Holon(page));
            } else if file.as_ref() != Ok(&store)
                && super::no_file::may_miss_an_edit_at_stop(
                    deleted_for,
                    asked,
                    self.world.disk.text(FILE),
                )
            {
                // The question comes now or at the next start; without it the
                // next rest is red.
                self.world.counts.add(match asked {
                    true => super::drawn::STOP_ASKED,
                    false => super::drawn::STOP_NOT_ASKED_YET,
                });
                expect = Some(Expect::Holon(page));
            } else if file.as_ref() != Ok(&store) {
                self.world.violations.push(format!(
                    "an edit in Holon from before the stop is not in the file at its rest, a person deleted the file {deleted_for:?} before, asked {asked}\nstore {store:?}\nfile  {file:?}"
                ));
            }
        }
        if quiet && rested && self.typed_holon && (self.no_old_text.is_some() || no_first_file) {
            let notices = self.world.core.as_ref().unwrap().notices();
            let kept = copied_words(&self.world.disk, &notices, &self.told_copies);
            let file = words_in(&self.file_text());
            // After a stop no take-in starts: the next start makes the copy.
            // Holon writes over no text that it did not take in.
            let unread = self.world.synced_text() != Some(self.file_text().as_str());
            let waits = if self.world.first_taken && !unread {
                BTreeSet::new()
            } else {
                let mut saved = self.world.store.clone();
                saved.mem = saved.saved.clone();
                self.world.counts.add(if self.world.first_taken {
                    STOP_BESIDE_UNREAD
                } else if no_first_file {
                    "stop before the first listing, no file yet"
                } else {
                    "stop before the first take-in, without an old text"
                });
                store_words(&saved, &page_id())
            };
            let lost = self.ledger.words.iter().find(|(word, w)| {
                w.side == Side::Holon
                    && !w.hidden
                    && !w.pending
                    && w.excused.is_none()
                    && !file.contains(*word)
                    && !kept.contains(*word)
                    && !waits.contains(*word)
            });
            self.world.counts.add("stop without an old text");
            if let Some((word, _)) = lost {
                self.world.violations.push(format!(
                    "{word} of Holon from before the stop is not in the file and in no kept copy at its rest: {notices:?}"
                ));
            }
        }
        self.end_process(0, rested && !self.failed.contains(&Kind::Save));
        self.expect = expect;
    }

    /// An answer that changed the page is over: the same broken text can come
    /// again, and its question with it.
    pub fn answer_had_effect(&mut self) {
        let text = self.file_text();
        if self.answered.is_some()
            && self
                .at_answer
                .as_ref()
                .is_some_and(|((file, _), ..)| *file != text)
        {
            self.world
                .counts
                .add("an answer changed the page before the next save or end");
            self.answered = None;
        }
    }

    pub fn crash(&mut self, back: usize) {
        self.end_process(back, false);
    }

    /// `saved_all`: a stop that came to rest, and no save of the store failed.
    fn end_process(&mut self, back: usize, saved_all: bool) {
        (self.cut_state, self.doubt) = (None, None);
        // After an end of the process the core is not sure of its last sync.
        self.sides.sure_gone.clear();
        let rows = Rows::of_store(&self.world.store, &page_id());
        // The answer whose job did not end is gone with the process.
        self.discarded = None;
        self.discarded_again.clear();
        // The user deleted the file while this write was open: the process ends
        // after the change, else the file is gone without a write.
        while let Some(id) = self
            .deleted_in
            .filter(|id| self.world.hub.open_ids().contains(id))
        {
            self.world.release(id, Fault::Hang);
        }
        if let Some(slot) = self.slot_beside_deleted.take() {
            self.old_file_in_slot = self.world.disk.text(&slot).is_some();
        }
        let notices = self.world.core.as_ref().unwrap().notices();
        let permitted = self.older_put_back();
        self.noted_put_back
            .extend(noted(&self.world.records.disk.notes, permitted));
        self.told_copies
            .extend(notices.iter().filter_map(|n| match &n.what {
                What::KeptCopy {
                    page: Some(PageOfCopy::HasBoth(_)),
                    ..
                } => None,
                What::KeptCopy { at, .. } => Some(at.as_str().to_string()),
                _ => None,
            }));
        if !self.told_copies.is_empty() {
            self.world
                .counts
                .add("an end of the process beside a kept copy");
        }
        self.old_mark &= !self.world.first_taken;
        self.answer_had_effect();
        let put_aside = self.answered.clone().filter(|_| self.answer_beside_edit);
        // The answer did nothing yet, and nobody edited since.
        if let Some((sides, ended, given_up)) = self.at_answer.take()
            && self.answered.is_some()
            && self.world.answers_ended == ended
        {
            let question = self.answered.take();
            if self.both_sides() == sides {
                self.world
                    .counts
                    .add("an answer is forgotten at the end of the process");
                if self.world.answer_in_doubt {
                    self.world
                        .counts
                        .add("a forgotten answer whose record can be saved");
                } else {
                    self.given_up = given_up;
                }
                self.forgotten = question;
            } else {
                self.world.counts.add("an answer is cut off beside an edit");
            }
        }
        let mut not_saved = self.over_shown.clone();
        not_saved.retain(|id, value| has_shown(&self.world.store.mem, id, value));
        let gone = self.world.store.mem.deleted.clone();
        let kept = self.plain_of_page() == self.plain;
        // A save brought the deleted page back, and the stop saved all of it.
        let lived = saved_all && self.page_deleted.is_some() && !self.world.page_is_deleted();
        let saved_before = lived && self.world.saved_since_removal;
        self.world.crash();
        // The load moved the damaged notes aside and told it to the core that
        // ends.
        self.notes_lost = false;
        let older = self.world.store.saved.clone();
        let words = |world: &World| {
            let mut s = world.store.clone();
            s.mem = s.saved.clone();
            store_words(&s, &page_id())
        };
        let newer = words(&self.world);
        if back > 0 {
            self.world.store.go_back(back);
        }
        let saved_deleted = Vec::from_iter(
            (self.world.store.older.iter()).map(|state| state.deleted.contains_key(&page_id())),
        );
        self.return_saved |= !lived
            && self.page_deleted.is_some()
            && super::page_deleted::return_is_saved(
                &saved_deleted,
                self.saved_at_deletion,
                self.world.store.saved.is_live(&page_id()),
            );
        self.world.read_first = self.world.store.saved != older;
        let files = &self.world.records.disk.files;
        if let Some(record) = files.iter().find(|r| r.file == self.world.file)
            && let Base::Known { text, .. } = &record.base
        {
            let new_ids: Vec<_> = record.new_ids.iter().map(|new| new.id.clone()).collect();
            let start = &self.world.store.saved;
            for word in back_beside_new_line(&gone, start, text, &new_ids, &self.deleted_bare) {
                self.world.counts.add(BACK_BESIDE_NEW_LINE);
                let copies = self.ledger.copies.entry(word).or_default();
                *copies = (*copies).max(1);
            }
        }
        // Nobody can know an act of Holon that no saved store holds.
        let saved = &self.world.store.saved;
        self.world
            .pasted_deleted
            .retain(|(line, _)| saved.deleted.contains_key(line));
        self.world
            .deleted_again
            .retain(|(line, _)| saved.is_live(line));
        if self.world.read_first {
            self.world.counts.add("start on an older store");
            if put_aside.is_some() {
                self.world
                    .counts
                    .add("an older store forgets an answer that an edit in Holon put aside");
                (self.answered, self.forgotten) = (None, put_aside);
            }
        }
        let saved: BTreeSet<String> = words(&self.world);
        not_saved.retain(|id, value| !has_shown(&self.world.store.saved, id, value));
        if !not_saved.is_empty() {
            self.world
                .counts
                .add("a value of Holon goes with a crash before its save");
        }
        self.over_shown.retain(|id, _| !not_saved.contains_key(id));
        if self.world.read_first {
            self.count_slot_text_gone(&newer, &saved);
        }
        let files = &self.world.records.disk.files;
        let record = files.iter().find(|r| r.file == self.world.file);
        let known = record.and_then(|r| r.store.as_ref());
        self.world.removal.store_behind = lacks_known(known, &self.world.store.saved);
        let counts = deletions_count(&self.world.store.saved, self.world.read_first, known);
        let unchanged = match counts {
            true => self.world.unchanged_words(),
            false => BTreeSet::new(),
        };
        let deleted = self.world.store.saved.deleted.values();
        let deleted = deleted.flat_map(|line| block_words(&line.block)).collect();
        let [on_no_disk, deletion_saved] =
            self.ledger
                .crash(&saved, &self.world.disk, saved_all, &unchanged, &deleted);
        if on_no_disk > 0 {
            self.world.counts.add(BACK_NOT_SAVED);
        }
        if deletion_saved > 0 {
            self.world
                .counts
                .add("a line that Holon brought back goes again: only its deletion was saved");
        }
        // The base of an older record is not the text of the last sync, and
        // the core cannot tell if the older app had read the file.
        let base = self.saved_text();
        self.world.saved_since_removal = saved_before
            || self.old_mark
            || self.world.has_unread_slot()
            || (self.world.disk.text(FILE)).is_some_and(|t| t != base);
        self.world.start();
        let kept_rows = Rows::of_store(&self.world.store, &page_id());
        if Layout::of(&kept_rows) != Layout::of(&rows) {
            self.sides.places.not_judged = Some("a crash before the places in Holon were saved");
        }
        if kept_rows != rows {
            self.sides
                .not_judged
                .get_or_insert("a crash before the texts in Holon were saved");
        }
        let files = &self.world.records.disk.files;
        let removes = files.iter().any(|r| {
            r.file == self.world.file
                && matches!(&r.open_write, Some(w) if matches!(w.change, FileChange::Remove { .. }))
        });
        if !removes
            && (std::mem::take(&mut self.world.deletion_seen) || self.back_seen == Some(true))
        {
            self.world.counts.add(super::page_deleted::SEEN_NOT_SAVED);
            self.world.sight_lost = true;
        }
        let back = self.page_deleted.is_some() && !self.world.page_is_deleted();
        if super::no_file::sight_is_forgotten(removes, back, self.back_seen) {
            self.back_seen = Some(false);
        }
        // The return went with the crash.
        let live = self.world.store.mem.is_live(&page_id());
        self.back_seen = self.back_seen.filter(|seen| live || !*seen);
        // The deletion went with the crash: the page is live, or not yet made.
        if !self.world.page_is_deleted() && !lived {
            self.page_deleted = None;
        }
        self.hidden_before
            .retain(|id, _| !self.world.store.mem.is_live(id));
        self.hidden_before
            .extend(hidden_values(&self.world.store, &page_id()));
        // A write that no saved store holds goes with the process; a value that
        // went before the end is still wanted.
        if kept || self.plain_gone {
            self.plain = self.plain_of_page();
            self.plain_gone &= self.world.page_is_deleted();
        }
        if self.world.read_first || !self.older_edits.is_empty() {
            let base = self.saved_base();
            let store = Rows::of_store(&self.world.store, &page_id());
            self.older_edits = store.other_than(&base).cloned().collect();
            if self.world.read_first {
                self.older_only = store.values();
                self.older_values = store.values();
                self.older_only.retain(|id, _| !base.has(id));
            }
        }
        let text = self.file_text();
        let mark = Some(TakenText::Known(TextHash::of(&text)));
        self.marked_lines.clear();
        for record in self
            .world
            .records
            .disk
            .files
            .iter()
            .filter(|r| r.being_taken_in == mark)
        {
            let base = match &record.base {
                Base::Known { text, .. } => Rows::of_text(text, &page_id()).unwrap_or_default(),
                _ => Rows::default(),
            };
            let page = Rows::of_text(&text, &page_id()).unwrap_or_default();
            let lines = read_outline(&text).map(|o| o.lines).unwrap_or_default();
            self.world
                .marked_new
                .push(MarkedNew::of(record.store.clone(), &lines));
            let deleted = &self.world.store.mem.deleted;
            let new: BTreeSet<_> = page.ids().filter(|id| !base.has(id)).cloned().collect();
            self.marked_back
                .extend(new.iter().filter(|id| deleted.contains_key(*id)).cloned());
            self.marked_lines.extend(new);
        }
        self.restarted = true;
        self.expect = None;
        self.know_the_base();
        if self.typed_holon {
            self.edit_without_base();
        }
        if self.world.read_first {
            self.no_old_text = Some(OLDER_STORE);
            let store = Rows::of_store(&self.world.store, &page_id());
            self.older_differs = Rows::of_text(&text, &page_id()).is_none_or(|file| file != store);
        }
        // The text of an open write that the file does not show.
        let file = words_in(&self.file_text());
        let records = &self.world.records.disk.files;
        let open = records.iter().filter_map(|r| r.open_write.as_ref());
        for write in open {
            if let FileChange::New { text, .. } | FileChange::Exchange { text, .. } = &write.change
            {
                let lost =
                    |w: &String| newer.contains(w) && !saved.contains(w) && !file.contains(w);
                self.copy_needed
                    .extend(words_in(text).into_iter().filter(lost));
            }
        }
        if newer
            .iter()
            .any(|w| !saved.contains(w) && !file.contains(w))
        {
            self.copy_allowed = Some("an open write, and the store is older");
        }
    }

    /// The older store lacks a word of a slot that the newer one had. Two
    /// forms: it has the last sync of the page still, or it lacks that too.
    fn count_slot_text_gone(&mut self, newer: &BTreeSet<String>, saved: &BTreeSet<String>) {
        let disk = &self.world.disk;
        let slots = disk.slots();
        let in_slots = slots
            .iter()
            .filter_map(|s| disk.text(&s.0))
            .flat_map(words_in);
        let lost: BTreeSet<String> = in_slots
            .filter(|w| newer.contains(w) && !saved.contains(w))
            .collect();
        let page = words_in(&self.file_text());
        if lost.is_subset(&page) {
            return;
        }
        let record = self
            .world
            .records
            .disk
            .files
            .iter()
            .find(|r| r.file == self.world.file);
        let has_sync = record
            .and_then(|r| r.store.as_ref())
            .is_none_or(|v| self.world.store.saved_has(v));
        self.world.counts.add(match has_sync {
            true => "the store goes back over a slot text alone",
            false => "the store goes back over a slot text and the last sync",
        });
    }

    /// Holon edits the line that the format cannot write into one it can.
    pub fn fix_bad(&mut self) {
        while let Some(line) = self.bad_line() {
            let word = self.ledger.type_word(Side::Holon, false);
            let writes = [BlockWrite::SetField {
                block: line.block.id,
                field: BlockWriteField::Content,
                value: Some(Value::String(word)),
            }];
            let before = store_words(&self.world.store, &page_id());
            let old = Rows::of_store(&self.world.store, &page_id());
            assert!(matches!(
                self.world.store.change(&[], &writes),
                Applied::Done(_)
            ));
            let after = store_words(&self.world.store, &page_id());
            let new = Rows::of_store(&self.world.store, &page_id());
            self.sides.holon.change(&old, &new, &page_id(), false);
            for buf in self.buffers.iter_mut().flatten() {
                buf.holon_did(&old, &new);
            }
            self.older_edited(&old, &new);
            self.ledger.entered(after.difference(&before));
            self.ledger
                .holon_typed_over(before.difference(&after).cloned());
            self.world.take_told();
            self.edit_without_base();
            self.expect = self.holon_expects();
        }
        self.bad = false;
        self.cut_state = None;
    }

    /// The first line of the page that the format cannot write.
    pub fn bad_line(&self) -> Option<StoredBlock> {
        self.bad_lines().into_iter().next()
    }

    pub fn bad_lines(&self) -> Vec<StoredBlock> {
        bad_lines(&self.world.store)
    }
}

/// The lines of the page in the store that the format cannot write.
pub fn bad_lines(store: &super::store::SimStore) -> Vec<StoredBlock> {
    let mut lines = page_lines(store, &page_id());
    lines.retain(|l| super::format::is_bad(&l.block.content));
    lines
}
