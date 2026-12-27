//! The notices in a case: answers and closes of a person, and which notice a
//! failed call may show.

use std::collections::BTreeSet;
use std::time::Duration;

use holon_file_sync::Event;
use holon_file_sync::decide::Asked;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::notice::Question;
use holon_file_sync::notice::Versions;
use holon_file_sync::notice::What;
use holon_file_sync::record::Base;
use holon_file_sync::record::Cause;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::LineId;
use holon_file_sync::types::PageId;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;

use super::calls::Kind;
use super::case::Action;
use super::case::BothSides;
use super::case::Case;
use super::case::FILE;
use super::case::SaveHow;
use super::case::page_id;
use super::disk::SimDisk;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::editors::page_lines;
use super::format::Outline;
use super::format::bad_line_text;
use super::format::read_outline;
use super::oracle::check_agree;
use super::oracle::words_in;
use super::property::format;

/// A person deleted the file of the page, Holon has a change that no file had,
/// and the user is asked.
pub fn gone_with_news(n: &Notice) -> bool {
    matches!(n.what, What::NoFile(WhyNoFile::GoneWithNews))
        && n.about == About::Page(page_id())
        && n.question.is_some()
}

/// A cut page is saved whole, and only the older store has a line.
pub const OLDER_LINE_BESIDE_WHOLE: &str =
    "a cut page saved whole beside a line that only the older store has";

/// Known limit.
pub const CUT_OFF_GIVEN_UP: &str =
    "an answer gives up a word that the disk cut off a save, and no read had it";

pub const STORE_GIVEN_UP: &str =
    "an answer gives up the text of the store that its question showed";

/// The words of a cut save that are not on the disk and that no read
/// gave to the core: only the program still has them.
pub fn cut_off(whole: &str, page: &str, reads: &BTreeSet<String>) -> BTreeSet<String> {
    let mut words = words_in(whole);
    words.retain(|w| !words_in(page).contains(w) && !reads.contains(w));
    words
}

/// Eight fixed forms are the whole input space of one word.
#[test]
fn an_answer_gives_up_only_a_cut_off_word_that_no_read_had() {
    for form in 0..8 {
        let [whole, page, read] = [1, 2, 4].map(|bit| form & bit != 0);
        let text = |has: bool| if has { "- w1" } else { "- " };
        let gone = cut_off(text(whole), text(page), &words_in(text(read)));
        assert_eq!(gone.contains("w1"), whole && !page && !read, "form {form}");
    }
}

/// Each form of one cut save of the page: a later save of the cut text hides
/// it, a later whole write or read has the word again, or the cut is in a slot.
#[test]
fn a_cut_save_loses_its_word_until_a_whole_text_has_it() {
    let cut_then_whole = ["- w1 w"].as_slice();
    let whole_again = ["- w1 w4", "- w1 w"].as_slice();
    for (later, read, slot, want) in [
        (cut_then_whole, false, false, true),
        (cut_then_whole, true, false, false),
        (whole_again, false, false, false),
        (cut_then_whole, false, true, false),
    ] {
        let mut disk = SimDisk::default();
        let path = if slot { ".holon/slots/s1" } else { FILE };
        let inode = disk.create(path, "- w1\n");
        disk.cut_next = true;
        disk.write_inode(inode, "- w1 w4");
        for text in later {
            disk.write_inode(inode, text);
        }
        let reads = if read {
            words_in("w4")
        } else {
            BTreeSet::new()
        };
        let lost = Vec::from_iter(disk.cut_lost.iter().cloned()).join(" ");
        let gone = cut_off(&lost, "- w1 w", &reads);
        assert_eq!(
            gone.contains("w4"),
            want,
            "{later:?} read {read} slot {slot}"
        );
    }
}

/// Both sides when a program left the page cut in a letter.
#[derive(Debug, Clone)]
pub struct AtCut {
    pub sides: BothSides,
    /// The lines that a slot waits to change then: id and new text.
    waits: BTreeSet<(String, String)>,
}

impl AtCut {
    /// `ids`: the lines of the store now, in the order of the page.
    fn permits(&self, now: &BothSides, ids: &[String]) -> bool {
        let mut sides = self.sides.clone();
        for (((line, _), (new, _)), id) in sides.1.iter_mut().zip(&now.1).zip(ids) {
            if self.waits.contains(&(id.clone(), new.1.clone())) {
                line.1 = new.1.clone();
            }
        }
        sides == *now
    }
}

/// The new texts of the lines of a slot that are in `old` too. `None`: the slot
/// has another change.
fn new_texts(old: &str, slot: &str) -> Option<Vec<(String, String)>> {
    let (mut old, new) = (read_outline(old).ok()?, read_outline(slot).ok()?);
    let mut texts = Vec::new();
    for (was, line) in old.lines.iter_mut().zip(&new.lines) {
        if was.text != line.text {
            texts.push((line.id.clone()?, line.text.clone()));
            was.text = line.text.clone();
        }
    }
    (old == new).then_some(texts)
}

/// All changes of two lines beside a cut page, with each set of waiting texts.
#[test]
fn beside_a_cut_page_only_the_texts_of_a_waiting_slot_come() {
    let text = |lines: &str| format!("#+ID: p1\n#+TITLE: page\n{lines}");
    let old = text("- w1 <<l1>>\n- w2 <<l2>>\n");
    let texts = |lines: &str| new_texts(&old, &text(lines));
    let new = |id: &str, word: &str| (id.to_string(), word.to_string());
    assert_eq!(texts("- w1 <<l1>>\n- w2 <<l2>>\n"), Some(vec![]));
    assert_eq!(
        texts("- w5 <<l1>>\n- w6 <<l2>>\n"),
        Some(vec![new("l1", "w5"), new("l2", "w6")])
    );
    for other in [
        "- w1 <<l1>>\n",
        "- w1 <<l1>>\n- w5\n",
        "- w1 <<l1>>\n  - w5 <<l2>>\n",
        "- w2 <<l2>>\n- w1 <<l1>>\n",
        "- w1 <<l1>>\n- w5 <<l2>>\n- w6 <<l3>>\n",
    ] {
        assert_eq!(texts(other), None, "{other}");
    }

    let ids = ["l1", "l2"].map(String::from);
    let sides = |file: &str, words: [&str; 2]| -> BothSides {
        let line = |w: &str| ((0, w.to_string(), None), None);
        (file.to_string(), words.map(line).to_vec())
    };
    let words = ["w1", "w2", "w5"];
    for bits in 0..4 {
        let waiting = [(1, new("l1", "w5")), (2, new("l2", "w5"))];
        let cut = AtCut {
            sides: sides("cut", ["w1", "w2"]),
            waits: waiting
                .iter()
                .filter(|(bit, _)| bits & bit != 0)
                .map(|(_, text)| text.clone())
                .collect(),
        };
        for first in words {
            for second in words {
                let good = (first == "w1" || first == "w5" && bits & 1 != 0)
                    && (second == "w2" || second == "w5" && bits & 2 != 0);
                let now = sides("cut", [first, second]);
                assert_eq!(cut.permits(&now, &ids), good, "{bits} {first} {second}");
                assert!(!cut.permits(&sides("other", [first, second]), &ids));
            }
        }
        let mut fewer = sides("cut", ["w1", "w2"]);
        fewer.1.pop();
        assert!(!cut.permits(&fewer, &ids[..1]));
        let mut deeper = sides("cut", ["w5", "w5"]);
        deeper.1[1].0.0 = 1;
        assert!(!cut.permits(&deeper, &ids));
    }
}

/// An edit of the line in Holon ends the refusal.
pub const UNWRITABLE_IN_HELP: &str =
    "a line that a take-in brought and that the format cannot write is edited in Holon";

/// The cause fits the text of the file (as it reads, `cut` in a letter) and
/// the page in Holon. `names`: its reason names a line of the page that the
/// format cannot write. `never`: a call ended with "no try will work".
pub fn cause_fits(
    cause: &Cause,
    read: &Result<Outline, String>,
    cut: bool,
    never: bool,
    names: bool,
) -> bool {
    match cause {
        Cause::Emptied => read.as_ref().is_ok_and(|o| o.lines.is_empty()),
        Cause::NoPage(_) => read.is_err() || never && !names,
        Cause::CutInLetter => cut,
        Cause::CannotWrite(_) => names,
        Cause::DiskRefuses(_) => never,
        _ => false,
    }
}

/// Three texts and three flags are the whole input space.
#[test]
fn only_the_text_of_the_refused_side_is_a_cause() {
    let why = || Reason("a reason".into());
    for form in 0..24 {
        let [cut, never, names] = [1, 2, 4].map(|bit| form & bit != 0);
        let text = ["", "- w1", "no line"][form / 8];
        let read = read_outline(text);
        let fits = |cause| cause_fits(&cause, &read, cut, never, names);
        let form = format!("{text:?} cut {cut} never {never} names {names}");
        let file_refused = text == "no line";
        assert_eq!(fits(Cause::CutInLetter), cut, "{form}");
        assert_eq!(fits(Cause::CannotWrite(why())), names, "{form}");
        if file_refused {
            assert!(fits(Cause::NoPage(why())), "{form}");
        } else if names || !never {
            assert!(!fits(Cause::NoPage(why())), "{form}");
        } else {
            assert!(fits(Cause::NoPage(why())), "{form}");
        }
        assert_eq!(fits(Cause::Emptied), text.is_empty(), "{form}");
        assert_eq!(fits(Cause::DiskRefuses(why())), never, "{form}");
    }
}

/// The refusal of a page cut in a letter: of its cut, or, while the text of
/// Holon cannot be written (`names_bad`), of that text, without a question.
fn is_cut_refusal(cause: &Cause, names_bad: bool) -> bool {
    match cause {
        Cause::CutInLetter => true,
        Cause::CannotWrite(_) => names_bad,
        _ => false,
    }
}

/// Each cause, with and without a line of Holon that the format cannot write.
#[test]
fn a_cut_page_is_refused_for_its_file_or_for_a_text_of_holon_that_cannot_be_written() {
    let why = || Reason("a reason".into());
    for names_bad in [false, true] {
        assert!(is_cut_refusal(&Cause::CutInLetter, names_bad));
        assert!(!is_cut_refusal(&Cause::NoPage(why()), names_bad));
        assert_eq!(
            is_cut_refusal(&Cause::CannotWrite(why()), names_bad),
            names_bad
        );
        assert!(!is_cut_refusal(&Cause::Emptied, names_bad));
        assert!(!is_cut_refusal(&Cause::DiskRefuses(why()), names_bad));
    }
}

pub const QUESTION_AGAIN: &str =
    "a question stands again after the file had another text since its answer";

pub const ASKED_TEXT_IN_HALF: &str =
    "an answer puts aside the asked text while a save of it is in two halves";

/// The one of `texts` that the question saw.
fn asked_text<'a>(
    mut texts: impl Iterator<Item = &'a str>,
    saw: Option<TextHash>,
) -> Option<&'a str> {
    texts.find(|text| Some(TextHash::of(text)) == saw)
}

/// The words of the text that an answer gives up, when the question showed
/// exactly this text. A kept copy excuses its words by itself. `page`: the page
/// of the store as a file; `None` when no file can show it.
pub fn words_given_up(
    choice: Choice,
    saw: Versions,
    file: &str,
    page: Option<&str>,
) -> BTreeSet<String> {
    match choice {
        Choice::AcceptRemoval => page
            .filter(|page| saw.page == Some(TextHash::of(page)))
            .map(words_in)
            .unwrap_or_default(),
        Choice::RewriteFromStore if saw.file == Some(TextHash::of(file)) => words_in(file),
        _ => BTreeSet::new(),
    }
}

/// w1 is only in the file, w2 only in the store.
#[test]
fn an_answer_gives_up_only_the_other_text_as_the_question_showed_it() {
    use Choice::*;
    let file = "- w1\n";
    let page = "- w2\n";
    let shown = Some(TextHash::of(file));
    let stored = Some(TextHash::of(page));
    let changed = Some(TextHash::of("- w3\n"));
    for (choice, of_file, of_page, gone) in [
        (AcceptRemoval, shown, stored, "w2"),
        (AcceptRemoval, shown, changed, ""),
        (AcceptRemoval, shown, None, ""),
        (RewriteFromStore, shown, stored, "w1"),
        (RewriteFromStore, changed, stored, ""),
        (RewriteFromStore, None, stored, ""),
        (RewriteFromStore, shown, None, "w1"),
        (RewriteFromStore, changed, None, ""),
    ] {
        let saw = Versions {
            file: of_file,
            page: of_page,
        };
        let got = words_given_up(choice, saw, file, Some(page));
        assert_eq!(got, words_in(gone), "{choice:?} {saw:?}");
    }
}

/// N17: each notice that a failed read may show, and one about something else.
#[test]
fn a_failed_read_is_told_only_about_the_file_its_page_and_its_lines() {
    let line = |id: &str| holon_api::EntityUri::block(id);
    let file = |at: &str| About::File(FileKey::parse(at).unwrap());
    for (about, allowed) in [
        (file(FILE), true),
        (file("other.outline"), false),
        (About::Page(page_id()), true),
        (About::Page(line("p2")), false),
        (About::Line(line("l1")), true),
        (About::Line(line("l9")), false),
        (About::Vault, false),
    ] {
        let n = Notice {
            about,
            what: What::CannotRead(Reason("x".into())),
            question: None,
        };
        let key = FileKey::parse(FILE).unwrap();
        let why = fault_allows(Kind::Read, &n, &key, &page_id(), |id| *id == line("l1"));
        assert_eq!(why.is_some(), allowed, "{n:?}");
    }
}

/// O4, all kinds of a call: another failed call says nothing of a second name.
#[test]
fn only_a_failed_look_at_a_slot_tells_its_second_name() {
    use Kind::*;
    let key = FileKey::parse(FILE).unwrap();
    let slot = holon_file_sync::file_port::SlotName(".holon/slots/s1".into());
    let n = Notice {
        about: About::File(key.clone()),
        what: What::Refused(Cause::SecondNameOfSlot { slot }),
        question: None,
    };
    for kind in [
        Read,
        List,
        Change,
        FreeSlot,
        LookAtSlot,
        ReadSlot,
        RemoveSlot,
        Keep,
        View,
        Apply,
        ApplyDecided,
        Save,
        SaveRecords,
        Follow,
    ] {
        let why = fault_allows(kind, &n, &key, &page_id(), |_| false);
        assert_eq!(why.is_some(), kind == LookAtSlot, "{kind:?}");
    }
}

/// The first half of a save `how` left the page without a text: deleted, or
/// emptied.
fn half_left_no_text(how: SaveHow, file: Option<&str>) -> bool {
    match how {
        SaveHow::DeleteCreate => file.is_none(),
        SaveHow::EmptyThenWrite => file == Some(""),
        SaveHow::InPlace | SaveHow::Rename => false,
    }
}

/// Each form of a save against each state of the file: only a deleted or an
/// emptied page lacks the text of the half.
#[test]
fn only_a_half_that_left_the_page_without_text_is_asked() {
    use SaveHow::*;
    for how in [InPlace, Rename, DeleteCreate, EmptyThenWrite] {
        for file in [None, Some(""), Some("- w1\n")] {
            let want = matches!(
                (how, file),
                (DeleteCreate, None) | (EmptyThenWrite, Some(""))
            );
            assert_eq!(half_left_no_text(how, file), want, "{how:?} over {file:?}");
        }
    }
}

#[test]
fn only_the_text_that_the_question_saw_is_put_aside() {
    let texts = ["- w1\n", "- w4\n"];
    let of = |text| Some(TextHash::of(text));
    assert_eq!(asked_text(texts.into_iter(), of("- w4\n")), Some("- w4\n"));
    assert_eq!(asked_text(texts.into_iter(), of("- w5\n")), None);
    assert_eq!(asked_text(texts.into_iter(), None), None);
}

/// A write that the disk refused has its next try in this time.
const REFUSED_TRY: Duration = Duration::from_secs(11 * 60);

pub const QUESTION_AFTER_EDITS: &str =
    "a question stands again after an edit in Holon beside its answer was taken back";

impl Case<'_> {
    /// The reason names a line of the page that the format cannot write.
    fn names_bad_line(&self, cause: &Cause) -> bool {
        let (Cause::NoPage(reason) | Cause::CannotWrite(reason)) = cause else {
            return false;
        };
        self.bad_lines()
            .iter()
            .any(|l| reason.0.contains(l.block.id.as_str()))
    }

    /// A text that cannot be written is refused as the text of its own side,
    /// and an answer cannot help the text of Holon.
    pub fn check_unwritable(&mut self) -> Result<(), String> {
        let text = self.file_text();
        let read = read_outline(&text);
        let cut = self.world.disk.is_cut(FILE);
        for n in self.world.core.as_ref().unwrap().notices() {
            let What::Refused(cause) = &n.what else {
                continue;
            };
            let of_holon = matches!(cause, Cause::CannotWrite(_));
            let of_file = matches!(cause, Cause::NoPage(_) | Cause::CutInLetter)
                && n.about == About::File(self.world.file.clone());
            let fits = cause_fits(cause, &read, cut, self.never, self.names_bad_line(cause));
            if (of_holon || of_file) && !fits {
                return Err(format!("a refusal without its cause: {n:?}, file\n{text}"));
            }
            if of_holon && n.question.is_some() {
                return Err(format!("no answer can help here, and it is asked: {n:?}"));
            }
            if of_holon {
                self.world.counts.add("refused CannotWrite");
            }
        }
        Ok(())
    }

    pub fn answer(&mut self, at: usize, pick: usize, agent: bool, old: bool) -> bool {
        let Some(core) = self.world.core.as_ref() else {
            return false;
        };
        let asked: Vec<Question> = core
            .notices()
            .into_iter()
            .filter_map(|n| n.question)
            .collect();
        if asked.is_empty() {
            return false;
        }
        let question = &asked[at % asked.len()];
        let choice = question.choices[pick % question.choices.len()];
        // The person chooses one text; the core can also find the answer late.
        self.forgotten = None;
        if !old {
            self.answer_beside_edit = false;
            self.at_answer = Some((
                self.both_sides(),
                self.world.answers_ended,
                self.given_up.clone(),
            ));
            let store = &self.world.store.mem;
            let page = store.is_live(&page_id()).then(|| store.subtree(&page_id()));
            let page = page.and_then(|p| format().render(&self.world.file, &p).ok());
            let page = page.as_ref().map(|p| p.text.as_ref());
            let other = words_given_up(choice, question.saw, &self.file_text(), page);
            if choice == Choice::AcceptRemoval && !other.is_empty() {
                self.world.counts.add(STORE_GIVEN_UP);
            }
            self.given_up.extend(other);
            if choice == Choice::AcceptRemoval {
                // It is the last act of the person: the page may go.
                self.back_seen = None;
            }
            self.copy_allowed = Some("an answer replaces a text");
            let aside = choice == Choice::RewriteFromStore;
            self.discarded = aside.then(|| self.file_text());
            if planted_faults::fault!(
                "holon-file-sync::judge-a-deletion-that-an-answer-took-back-needs-a-notice",
                aside,
                false
            ) {
                self.sides.sure_gone.clear();
            }
            if aside && let Some(text) = self.asked_in_half(question.saw.file) {
                self.world.counts.add(ASKED_TEXT_IN_HALF);
                self.discarded = Some(text);
            }
            let disk = &self.world.disk;
            if aside {
                // Also of a cut save that later saves of the cut text hide.
                let lost = Vec::from_iter(disk.cut_lost.iter().cloned()).join("\n");
                let cut_off = cut_off(&lost, &self.file_text(), &self.world.all_reads);
                if !cut_off.is_empty() {
                    self.world.counts.add(CUT_OFF_GIVEN_UP);
                }
                self.given_up.extend(cut_off);
            }
            // It can do nothing while the folder is gone or the page is
            // damaged, or while the format cannot write a line of the page.
            self.answer_waits = self.world.disk.folder_gone
                || self.world.store.damage.is_some()
                || self.bad_line().is_some();
            let can_act = self.world.inbox.is_empty() && !self.answer_waits;
            self.answered = can_act.then(|| question.clone());
            self.reads_at_answer = self.world.page_read_texts.len();
        }
        self.expect = None;
        self.sides.not_judged = Some("an answer replaces a text");
        let before = self
            .asked_before
            .iter()
            .find(|q| q.asked == question.asked && q.saw != question.saw);
        if old && before.is_some() {
            self.world
                .counts
                .add("answer on versions from before an edit");
        }
        let saw = match (old, before) {
            (false, _) => question.saw,
            (true, Some(before)) => before.saw,
            (true, None) => Versions {
                file: None,
                page: None,
            },
        };
        let by = if agent {
            By::Agent("an agent".into())
        } else {
            By::User
        };
        self.world.counts.add(format!(
            "answer {choice:?}{}{}",
            if agent { " by an agent" } else { "" },
            if old { " late" } else { "" }
        ));
        self.world.step(Event::Answer(
            question.asked.clone(),
            Answer { choice, saw, by },
        ));
        true
    }

    /// The text of a save whose first half left the page without a text, when
    /// the question saw it.
    fn asked_in_half(&self, saw: Option<TextHash>) -> Option<String> {
        let file = self.world.disk.text(FILE);
        let halves = self.half.iter().zip(&self.buffers);
        let texts = halves
            .filter(|(how, _)| how.is_some_and(|how| half_left_no_text(how, file)))
            .filter_map(|(_, buf)| buf.as_ref().map(|b| b.read.as_str()));
        asked_text(texts, saw).map(str::to_string)
    }

    pub fn remember_questions(&mut self) {
        let core = self.world.core.as_ref().expect("the core runs");
        self.asked_before
            .extend(core.notices().into_iter().filter_map(|n| n.question));
    }

    /// The state at a cut of the page. `None`: a slot that waits can change
    /// more than the text of a line of the store.
    pub fn at_cut(&self) -> Option<AtCut> {
        let ids = self.store_ids();
        let mut waits = BTreeSet::new();
        for slot in self.world.disk.slots() {
            let shown = self.world.disk.shown(&slot.0).unwrap();
            let mut rows = self.world.records.disk.slots.iter();
            let row = rows.find(|r| r.name == slot)?;
            if row.decided.0 == shown.stamp {
                continue;
            }
            let Base::Known { text: old, .. } = &row.old else {
                return None;
            };
            waits.extend(new_texts(old, &shown.text)?);
        }
        waits.iter().all(|(id, _)| ids.contains(id)).then(|| AtCut {
            sides: self.both_sides(),
            waits,
        })
    }

    fn store_ids(&self) -> Vec<String> {
        page_lines(&self.world.store, &page_id())
            .iter()
            .map(|l| l.block.id.id().to_string())
            .collect()
    }

    /// At a rest: a page cut in a letter has one refusal, and
    /// both sides are as they were when its program stopped, with the texts of
    /// the slots that waited then.
    pub fn check_cut(&mut self) -> Result<(), String> {
        if !self.world.disk.is_cut(FILE) {
            self.cut_state = None;
            return Ok(());
        }
        let notices = self.world.core.as_ref().unwrap().notices();
        let refusals = notices
            .iter()
            .filter(|n| match &n.what {
                What::Refused(cause) => is_cut_refusal(cause, self.names_bad_line(cause)),
                _ => false,
            })
            .count();
        if refusals != 1 {
            return Err(format!(
                "a page cut in a letter has {refusals} refusals at rest: {notices:?}"
            ));
        }
        self.world.counts.add("page cut in a letter at a rest");
        let now = self.both_sides();
        let ids = self.store_ids();
        let before = self.cut_state.take();
        if let Some(before) = before.as_ref().filter(|b| !b.permits(&now, &ids)) {
            return Err(format!(
                "a page cut in a letter changed a side\nbefore {before:?}\nafter  {now:?}"
            ));
        }
        if before.as_ref().is_some_and(|b| b.sides != now) {
            self.world
                .counts
                .add("a slot text is taken in beside a page cut in a letter");
        }
        self.cut_state = Some(AtCut {
            sides: now,
            waits: before.map(|b| b.waits).unwrap_or_default(),
        });
        Ok(())
    }

    /// At a rest that needs a person: a refusal waits for an answer or an
    /// edit, and a page cut in a letter for its program or an edit. The number
    /// of times a person helped.
    pub fn help(&mut self) -> Result<u64, String> {
        for n in 0..8 {
            let notices = self.world.core.as_ref().unwrap().notices();
            let refused = notices.iter().find_map(|n| match &n.what {
                // The user leaves the file of another program where it is.
                What::Refused(Cause::SecondNameOfSlot { slot })
                    if self.world.disk.is_planted(slot) =>
                {
                    None
                }
                What::Refused(cause) => Some((cause.clone(), n.question.clone())),
                _ => None,
            });
            let text = self.file_text();
            let cut = self.world.disk.is_cut(FILE);
            let live = self.world.store.mem.is_live(&page_id());
            // Without a link the refusal is about a made page, not about p1.
            let page_there = live && self.world.linked && self.world.recorded;
            let odd = self.ledger.tick % 2 == 1;
            self.check_cut()?;
            let waited = std::mem::take(&mut self.answer_waits);
            if let Some(forgotten) = self.forgotten.take()
                && (cut
                    || read_outline(&text).is_ok_and(|o| o.lines.is_empty())
                    || read_outline(&text).is_err())
            {
                let again =
                    |q: &Question| (&q.asked, &q.choices) == (&forgotten.asked, &forgotten.choices);
                if !notices
                    .iter()
                    .any(|n| n.question.as_ref().is_some_and(again))
                {
                    return Err(format!(
                        "the end of the process cut an answer off, and its question {forgotten:?} does not stand again: {notices:?}"
                    ));
                }
                self.world
                    .counts
                    .add("a forgotten answer has its question again");
            }
            let Some((cause, question)) = refused else {
                let told = notices.iter().any(|n| match &n.about {
                    About::File(file) => *file == self.world.file,
                    About::Page(page) => *page == page_id(),
                    _ => false,
                });
                if waited && !told {
                    check_agree(&self.world.store, &page_id(), &text, self.title_line_gone)
                        .map_err(|e| {
                            format!("an answer had no effect, and no notice says so: {e}")
                        })?;
                }
                return Ok(n);
            };
            self.before_help.push(notices.clone());
            if waited {
                self.world
                    .counts
                    .add("an answer waits, and a refusal stands after it");
            }
            if matches!(cause, Cause::CannotWrite(_)) {
                self.check_unwritable()?;
                self.world.counts.add(UNWRITABLE_IN_HELP);
                self.fix_bad();
                self.settle()?;
                continue;
            }
            // An edit of Holon helps nobody here, so only the first turn has
            // it.
            let turn = match (self.ledger.tick + n) % 3 {
                1 if n > 0 => 0,
                turn => turn,
            };
            // Only its program can help a cut page that the store lacks.
            let turn = if question.is_none() && !live { 0 } else { turn };
            if cut && turn < 2 {
                if turn == 0 {
                    self.world.counts.add("a cut page saved whole");
                    let inode = self.world.disk.inode_of(FILE).unwrap();
                    let whole = self.world.disk.inodes[&inode].whole.clone();
                    self.sides.saved(&whole, &whole, &whole, &page_id(), false);
                    self.world.disk.write_in_place(FILE, &whole);
                    self.world.page_saved();
                    self.touched();
                    self.typed_file = true;
                    self.expect_file(&whole);
                    if !self.older_extra.is_empty() {
                        self.world.counts.add(OLDER_LINE_BESIDE_WHOLE);
                    }
                } else {
                    // It waits, as for each refusal.
                    self.world.counts.add("an edit of Holon beside a cut page");
                    self.holon(HolonOp::AddAfter, n as usize, 0);
                }
                self.settle()?;
                continue;
            }
            let read = read_outline(&text);
            // The question is about the page then, not about this text.
            let page_asks = self.page_asks();
            let names = self.names_bad_line(&cause);
            if !cause_fits(&cause, &read, cut, self.never, names) {
                return Err(format!(
                    "a refusal without its cause: {cause:?}, file\n{text}"
                ));
            }
            self.world.counts.add(match &cause {
                Cause::Emptied => "refused Emptied",
                Cause::NoPage(_) => "refused NoPage",
                Cause::CutInLetter => "refused CutInLetter",
                Cause::DiskRefuses(_) => "refused DiskRefuses",
                Cause::PathTaken { .. } => "refused PathTaken",
                Cause::SecondFile { .. } => "refused SecondFile",
                Cause::CannotWrite(_) => "refused CannotWrite",
                Cause::NoPath(_) => "refused NoPath",
                Cause::ShareNotHere => "refused ShareNotHere",
                Cause::WouldLose { .. } => "refused WouldLose",
                Cause::SecondNameOfSlot { .. } => "refused SecondNameOfSlot",
            });
            if let Some(asked) = question
                .as_ref()
                .filter(|q| self.answered.take().as_ref() == Some(q))
            {
                // A read since the answer gave another text: the answer was
                // late and the same question stands again.
                let reads = &self.world.page_read_texts[self.reads_at_answer..];
                // An edit in Holon put the answer aside, and a second one
                // brought the page of the question back.
                let edited = planted_faults::fault!(
                    "holon-file-sync::judge-an-edit-beside-an-answer-can-bring-its-question-back",
                    self.answer_beside_edit,
                    false
                );
                if edited {
                    self.world.counts.add(QUESTION_AFTER_EDITS);
                } else if !reads
                    .iter()
                    .any(|read| Some(read) != asked.saw.file.as_ref())
                {
                    return Err(format!("an answer had no effect: {question:?}"));
                }
                self.world.counts.add(QUESTION_AGAIN);
            }
            if matches!(cause, Cause::DiskRefuses(_)) && self.world.page_is_deleted() {
                // Nobody can edit the page: the write waits for its next try.
                self.check_removal_not_done(false)?;
                self.world
                    .counts
                    .add("a removal that the disk refuses is told");
                self.world.pass(REFUSED_TRY);
                self.expect = None;
            } else if matches!(cause, Cause::DiskRefuses(_)) {
                self.holon(HolonOp::AddAfter, n as usize, 0);
                self.expect = None;
            } else if self.never && odd || question.is_none() && (!live || page_asks) {
                if question.is_none() && !live {
                    self.world
                        .counts
                        .add("a refusal of a page that the store lacks");
                } else if page_asks {
                    self.world
                        .counts
                        .add("a refused text beside the question about its page");
                }
                // The text of the file is refused: the user changes it.
                self.act(&Action::Open { buffer: 0 });
                let typed = self.act(&Action::Type {
                    buffer: 0,
                    op: TextOp::Add,
                    at: 0,
                    other: 0,
                });
                if !typed {
                    let bad = format!("* {}", bad_line_text(""));
                    let rest = Vec::from_iter(text.lines().filter(|l| !l.starts_with(&bad)));
                    // The lines of a page of the store keep their ids.
                    let ids_stay = page_asks && read_outline(&rest.join("\n")).is_ok();
                    let mut whole = match ids_stay {
                        true => rest,
                        false => Vec::from_iter(text.lines().filter(|line| {
                            read_outline(line.trim_start()).is_ok() || line.starts_with("#+")
                        })),
                    };
                    // A line can stand too deep once its parent is gone.
                    if read_outline(&whole.join("\n")).is_err() {
                        let mut kept = Vec::new();
                        for line in whole {
                            kept.push(line);
                            if read_outline(&kept.join("\n")).is_err() {
                                kept.pop();
                            }
                        }
                        whole = kept;
                    }
                    let buf = self.buffers[0].as_mut().unwrap();
                    buf.edit(whole.join("\n") + "\n");
                }
                self.act(&Action::Save {
                    buffer: 0,
                    how: SaveHow::InPlace,
                });
                self.expect = None;
            } else if question.is_none() {
                return Err(format!("no question for {cause:?}"));
            } else {
                if page_there {
                    self.world
                        .counts
                        .add("a refusal of a page of the store has its question");
                }
                self.answer(0, self.ledger.tick as usize / 2, false, false);
            }
            self.settle()?;
        }
        Err("a refusal stands after a person helped eight times".into())
    }

    /// The user is asked about the page, which has no file.
    pub fn page_asks(&self) -> bool {
        let notices = (self.world.core.as_ref()).map_or(Vec::new(), |core| core.notices());
        (notices.iter().filter_map(|n| n.question.as_ref()))
            .any(|q| q.asked == Asked::Page(page_id()))
    }

    /// A closed notice is gone at once (O6: its cause is the user's reading).
    pub fn close(&mut self, at: usize) -> bool {
        let Some(core) = self.world.core.as_ref() else {
            return false;
        };
        let lines: Vec<Notice> = core
            .notices()
            .into_iter()
            .filter(|n| matches!(n.about, About::Line(_)))
            .collect();
        if lines.is_empty() {
            return false;
        }
        let closed = lines[at % lines.len()].clone();
        self.close_notice(closed);
        true
    }

    /// The notice of the copy is gone at once, and no other changes.
    pub fn close_copy(&mut self, at: usize) -> bool {
        let Some(core) = self.world.core.as_ref() else {
            return false;
        };
        let mut want = core.notices();
        let copies: Vec<usize> = (want.iter().enumerate())
            .filter(|(_, n)| matches!(n.what, What::KeptCopy { .. }))
            .map(|(no, _)| no)
            .collect();
        if copies.is_empty() {
            return false;
        }
        let closed = want.remove(copies[at % copies.len()]);
        let What::KeptCopy { at, saved, .. } = &closed.what else {
            unreachable!("only the notices of copies are drawn")
        };
        self.world.counts.add("close the notice of a kept copy");
        if !matches!(
            &closed.what,
            What::KeptCopy {
                page: Some(PageOfCopy::HasBoth(_)),
                ..
            }
        ) {
            self.told_copies.insert(at.as_str().to_string());
        }
        self.closed_copies.insert(
            at.as_str().to_string(),
            super::kept_told::Closed {
                notice: closed.clone(),
                saved: *saved,
                kept_last: self.world.kept_last.get(at.as_str()).copied(),
                start: self.world.starts,
                is_saved: false,
            },
        );
        self.world
            .step(Event::Close(closed.about.clone(), closed.what.clone()));
        let now = self.world.core.as_ref().unwrap().notices();
        if now != want {
            self.world.violations.push(format!(
                "the user closed {closed:?}: expected {want:?}, the notices are {now:?}"
            ));
        }
        true
    }

    /// Only a note that lives by itself ends; a notice with a cause stays until
    /// the cause goes, and no other notice changes.
    pub fn close_notice(&mut self, closed: Notice) {
        assert!(
            matches!(closed.about, About::Line(_)),
            "{closed:?} is not about a line"
        );
        let ends = matches!(
            closed.what,
            What::PutBack | What::Overruled(_) | What::OldTitle(_) | What::LinesStay(_)
        );
        self.world.counts.add(if ends {
            "close a line notice"
        } else {
            "close a line notice with a cause"
        });
        if let Some(lines) = lines_stay(&closed) {
            self.stay_closed.extend(lines.iter().cloned());
            self.sides.told_and_closed(lines);
        }
        let mut want = self.world.core.as_ref().unwrap().notices();
        want.retain(|n| !(ends && *n == closed));
        self.world.removal.note_closed(&closed);
        self.world
            .step(Event::Close(closed.about.clone(), closed.what.clone()));
        let now = self.world.core.as_ref().unwrap().notices();
        if now != want {
            self.world.violations.push(format!(
                "the user closed {closed:?}: expected {want:?}, the notices are {now:?}"
            ));
        }
    }
}

/// The lines that a saved text lacks and that stay.
pub fn lines_stay(n: &Notice) -> Option<&BTreeSet<holon_file_sync::types::LineId>> {
    match &n.what {
        What::LinesStay(lines) => Some(lines),
        _ => None,
    }
}

/// The notice that a failed call of this kind may show (O4), with its reason
/// from the cards. It ends at the next rest without a fault (O6).
pub fn fault_allows(
    kind: Kind,
    n: &Notice,
    file: &FileKey,
    page: &PageId,
    of_page: impl Fn(&LineId) -> bool,
) -> Option<&'static str> {
    let ours = match &n.about {
        About::File(f) => f == file || matches!(&n.what, What::KeptCopy { at, .. } if at == f),
        About::Page(p) => p == page,
        About::Line(line) => of_page(line),
        About::Vault => matches!(n.what, What::RecordNotSaved(_)),
    };
    if !ours {
        return None;
    }
    use Kind::*;
    match (kind, &n.what) {
        (Read | List | ReadSlot | LookAtSlot, What::CannotRead(_)) => {
            Some("a read failed: the file cannot be read for now")
        }
        (
            Change | FreeSlot | RemoveSlot | Keep | View | Apply | ApplyDecided | Save,
            What::WriteWaits(_),
        ) => Some("a write failed: it waits for its next try"),
        (Change | Apply | ApplyDecided, What::KeptCopy { .. }) => {
            Some("the end of a write is not known: the text it replaced is kept")
        }
        (Change | FreeSlot | ReadSlot | RemoveSlot, What::TextWaitsInSlot(_)) => {
            Some("a write through a slot failed: the user's text waits in the slot")
        }
        (LookAtSlot, What::Refused(Cause::SecondNameOfSlot { .. }))
            if planted_faults::fault!(
                "holon-file-sync::judge-a-late-look-tells-no-second-name",
                true,
                false
            ) =>
        {
            Some("a look came late: it tells the second name from before")
        }
        (SaveRecords, What::RecordNotSaved(_)) => Some("the record store did not take the commit"),
        _ => None,
    }
}
